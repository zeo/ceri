// self-contained wpt-style css and dom conformance suite exercising the public engine pipeline

use ceri_engine::{
    Browser, Canvas, Document, EngineHost, InputEvent, KeyModifiers, LayoutDocument, PointerButton,
    ResourceBundle, Size, Stylesheet, layout,
};
use std::sync::Arc;

const VIEWPORT: Size = Size {
    width: 400.0,
    height: 300.0,
};

fn bundle(html: &str) -> ResourceBundle {
    let mut resources = ResourceBundle::default();
    resources
        .insert(
            "/index.html",
            "text/html; charset=utf-8",
            html.as_bytes().to_vec(),
        )
        .expect("index resource");
    resources
}

fn open_host(html: &str, viewport: Size) -> EngineHost {
    let mut host = EngineHost::new(Browser::new(bundle(html)), viewport);
    host.navigate("https://app.ceri.invalid/index.html")
        .expect("page should load");
    host
}

fn open_browser(html: &str) -> Browser {
    let mut browser = Browser::new(bundle(html));
    browser
        .navigate("https://app.ceri.invalid/index.html")
        .expect("page should load");
    browser
}

fn text_of(host: &mut EngineHost, id: &str) -> String {
    let found = {
        let document = host.browser().document().expect("document");
        let document = document.borrow();
        document
            .find_element_by_id(id)
            .map(|node| document.text_content(node))
    };
    found.unwrap_or_else(|| {
        panic!(
            "#{id} missing; logs: {:?}",
            host.browser_mut().console_logs()
        )
    })
}

fn set_attr(host: &mut EngineHost, id: &str, name: &str, value: &str) {
    let document = host.browser().document().expect("document");
    let node = document
        .borrow()
        .find_element_by_id(id)
        .unwrap_or_else(|| panic!("#{id} missing"));
    assert!(
        document
            .borrow_mut()
            .set_attribute(node, name, value.to_string())
    );
}

fn pixel_at(canvas: &Canvas, x: u32, y: u32) -> [u8; 4] {
    let offset = y as usize * canvas.bytes_per_row() + x as usize * 4;
    let pixels = canvas.rgba_pixels();
    [
        pixels[offset],
        pixels[offset + 1],
        pixels[offset + 2],
        pixels[offset + 3],
    ]
}

fn render_frame(host: &mut EngineHost) -> Arc<Canvas> {
    host.render()
        .expect("render should succeed")
        .expect("frame should be produced")
        .canvas
}

fn assert_no_uncaught(browser: &mut Browser) {
    let errors: Vec<_> = browser
        .console_logs()
        .iter()
        .filter(|line| line.starts_with("Uncaught"))
        .cloned()
        .collect();
    assert!(errors.is_empty(), "uncaught script errors: {errors:?}");
}

fn assert_script_pass(html: &str) {
    let mut browser = open_browser(html);
    for _ in 0..3 {
        browser.advance_time(16).expect("timers");
    }
    assert_no_uncaught(&mut browser);
    let document = browser.document().expect("document");
    let document = document.borrow();
    let out = document
        .find_element_by_id("out")
        .expect("#out result element");
    let text = document.text_content(out);
    assert_eq!(text, "PASS", "conformance check failed: {text}");
}

fn parse_f32_text(host: &mut EngineHost, id: &str) -> f32 {
    let raw = text_of(host, id);
    raw.trim()
        .parse::<f32>()
        .unwrap_or_else(|e| panic!("expected float in #{id}, got {raw:?}: {e}"))
}

fn snap(host: &mut EngineHost) {
    assert!(
        host.click_id("snap").expect("snap click should succeed"),
        "#snap button should handle click"
    );
}

mod css_transitions {
    use super::*;

    #[test]
    fn shorthand_margin_change_drives_longhand_margin_top_transition() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0 }
                #box { width: 40px; height: 20px; margin: 10px 20px; transition: margin-top 200ms linear }
                #box.moved { margin: 90px 20px }
            </style>
            <div id="box"></div><button id="snap">s</button><p id="y"></p><p id="log"></p>
            <script>
                const box = document.getElementById("box");
                const y = document.getElementById("y");
                const log = document.getElementById("log");
                document.getElementById("snap").addEventListener("click", () => {
                    y.textContent = String(box.getBoundingClientRect().top);
                });
                for (const type of ["transitionrun", "transitionstart", "transitionend"]) {
                    box.addEventListener(type, (e) => {
                        log.textContent += type + ":" + e.propertyName + "|";
                    });
                }
            </script>"#,
            VIEWPORT,
        );
        snap(&mut host);
        let initial_y = parse_f32_text(&mut host, "y");
        assert!((initial_y - 10.0).abs() < 0.5, "initial y={initial_y}");

        set_attr(&mut host, "box", "class", "moved");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        assert_eq!(
            text_of(&mut host, "log"),
            "transitionrun:margin-top|transitionstart:margin-top|"
        );

        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);
        let mid_y = parse_f32_text(&mut host, "y");
        assert!(
            mid_y > 30.0 && mid_y < 70.0,
            "margin change should transition margin-top smoothly, got y={mid_y}"
        );

        host.input(InputEvent::AdvanceTime(150)).unwrap();
        snap(&mut host);
        let end_y = parse_f32_text(&mut host, "y");
        assert!((end_y - 90.0).abs() < 0.5, "end y={end_y}");
        assert_eq!(
            text_of(&mut host, "log"),
            "transitionrun:margin-top|transitionstart:margin-top|transitionend:margin-top|"
        );
    }

    #[test]
    fn longhand_margin_and_padding_changes_drive_shorthand_transitions() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0 }
                #box {
                    box-sizing: content-box;
                    width: 40px; height: 20px;
                    margin: 10px; padding: 4px;
                    transition: margin 200ms linear, padding 200ms linear;
                }
                #box.wide { margin-left: 90px; padding-left: 44px; }
            </style><div id="box"></div><button id="snap">s</button><p id="x"></p><p id="w"></p><p id="log"></p>
            <script>
                const box = document.getElementById("box");
                const log = document.getElementById("log");
                document.getElementById("snap").addEventListener("click", () => {
                    const r = box.getBoundingClientRect();
                    document.getElementById("x").textContent = String(r.left);
                    document.getElementById("w").textContent = String(r.width);
                });
                box.addEventListener("transitionrun", (e) => {
                    log.textContent += e.propertyName + ",";
                });
            </script>"#,
            VIEWPORT,
        );
        set_attr(&mut host, "box", "class", "wide");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);
        let x = parse_f32_text(&mut host, "x");
        let w = parse_f32_text(&mut host, "w");
        assert!(x > 35.0 && x < 65.0, "mid margin-left x={x}");
        assert!(w > 58.0 && w < 78.0, "mid padding-left box width={w}");
        let events = text_of(&mut host, "log");
        assert!(events.contains("margin-left,"), "{events}");
        assert!(events.contains("padding-left,"), "{events}");
        assert!(!events.contains("margin-top,"), "{events}");
    }

    #[test]
    fn inset_border_gap_flex_and_background_shorthand_longhand_transitions() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                #pos {
                    position: absolute;
                    inset: 10px auto auto 10px;
                    width: 40px; height: 40px;
                    border: thin solid #000000;
                    background: #000000;
                    transition: inset 200ms linear, border-top-width 200ms linear, background-color 200ms linear;
                }
                #pos.active {
                    top: 90px;
                    border: 9px solid #000000;
                    background: #ffffff;
                }
                #row {
                    display: flex;
                    gap: 0px;
                    width: 200px;
                    transition: column-gap 200ms linear;
                }
                #row.spread { gap: 0px 80px; }
                #a, #b { width: 20px; height: 10px }
            </style>
            <div id="pos"></div>
            <div id="row"><div id="a"></div><div id="b"></div></div>
            <button id="snap">s</button><p id="top"></p><p id="btw"></p><p id="gap"></p>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    const pos = document.getElementById("pos");
                    document.getElementById("top").textContent = String(pos.getBoundingClientRect().top);
                    document.getElementById("btw").textContent = String(parseFloat(getComputedStyle(pos).borderTopWidth));
                    const a = document.getElementById("a").getBoundingClientRect();
                    const b = document.getElementById("b").getBoundingClientRect();
                    document.getElementById("gap").textContent = String(b.left - a.right);
                });
            </script>"#,
            VIEWPORT,
        );
        let _ = render_frame(&mut host);
        set_attr(&mut host, "pos", "class", "active");
        set_attr(&mut host, "row", "class", "spread");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);

        let top = parse_f32_text(&mut host, "top");
        let btw = parse_f32_text(&mut host, "btw");
        let gap = parse_f32_text(&mut host, "gap");
        assert!(top > 35.0 && top < 65.0, "mid top={top}");
        assert!(
            btw > 3.0 && btw < 7.0,
            "thin(1px) -> 9px mid border-top-width={btw}"
        );
        assert!(gap > 25.0 && gap < 55.0, "mid column-gap={gap}");

        let canvas = render_frame(&mut host);
        let bg = pixel_at(&canvas, 30, (top + 20.0) as u32);
        assert!(
            bg[0] > 80 && bg[0] < 180 && bg[1] > 80 && bg[1] < 180 && bg[2] > 80 && bg[2] < 180,
            "background shorthand should drive background-color transition, got {bg:?}"
        );
    }

    #[test]
    fn transition_longhands_cycle_and_last_match_wins() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0 }
                #cycled {
                    width: 20px; height: 20px;
                    margin-left: 0px; margin-top: 0px;
                    transition-property: margin-left, margin-top;
                    transition-duration: 200ms;
                    transition-timing-function: linear;
                }
                #cycled.go { margin-left: 100px; margin-top: 100px; }
                #override {
                    width: 20px; height: 20px;
                    margin: 0px;
                    transition: margin 100ms linear, margin-top 400ms linear;
                }
                #override.go { margin: 80px; }
                #killed {
                    width: 20px; height: 20px;
                    margin-left: 0px;
                    transition: margin-left 400ms linear;
                    transition-duration: 0s;
                }
                #killed.go { margin-left: 100px; }
            </style>
            <div id="cycled"></div>
            <div id="override"></div>
            <div id="killed"></div>
            <button id="snap">s</button><p id="cx"></p><p id="cy"></p><p id="ox"></p><p id="ogap"></p><p id="kx"></p>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    const c = document.getElementById("cycled").getBoundingClientRect();
                    const o = document.getElementById("override").getBoundingClientRect();
                    const k = document.getElementById("killed").getBoundingClientRect();
                    document.getElementById("cx").textContent = String(c.left);
                    document.getElementById("cy").textContent = String(c.top);
                    document.getElementById("ox").textContent = String(o.left);
                    document.getElementById("ogap").textContent = String(o.top - c.bottom);
                    document.getElementById("kx").textContent = String(k.left);
                });
            </script>"#,
            VIEWPORT,
        );
        set_attr(&mut host, "cycled", "class", "go");
        set_attr(&mut host, "override", "class", "go");
        set_attr(&mut host, "killed", "class", "go");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);

        let cx = parse_f32_text(&mut host, "cx");
        let cy = parse_f32_text(&mut host, "cy");
        let kx = parse_f32_text(&mut host, "kx");
        assert!(
            cx > 35.0 && cx < 65.0 && cy > 35.0 && cy < 65.0,
            "cycled longhand duration should drive both margins, got ({cx}, {cy})"
        );
        assert!(
            (kx - 100.0).abs() < 0.5,
            "transition-duration: 0s override should snap immediately, got x={kx}"
        );

        // at 200ms, margin-left (100ms) is finished while margin-top (400ms) is halfway
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);
        let ox = parse_f32_text(&mut host, "ox");
        let ogap = parse_f32_text(&mut host, "ogap");
        assert!(
            (ox - 80.0).abs() < 0.5,
            "shorthand margin-left should finish at 100ms, got x={ox}"
        );
        assert!(
            ogap > 25.0 && ogap < 55.0,
            "last matching margin-top 400ms should win over margin 100ms, got top_gap={ogap}"
        );
    }

    #[test]
    fn multi_item_box_shadow_transitions_pad_different_lengths_and_handle_none_and_inset() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                #grow {
                    position: absolute; left: 20px; top: 20px; width: 40px; height: 40px;
                    background: #ffffff;
                    box-shadow: 0px 0px 0px 0px #ff0000;
                    transition: box-shadow 200ms linear;
                }
                #grow.multi {
                    box-shadow: 0px 0px 0px 0px #ff0000, 60px 0px 0px 0px #0000ff;
                }
                #fromnone {
                    position: absolute; left: 20px; top: 100px; width: 40px; height: 40px;
                    background: #ffffff;
                    transition: box-shadow 200ms linear;
                }
                #fromnone.lit {
                    box-shadow: 80px 0px 0px 0px #ff0000;
                }
                #mismatch {
                    position: absolute; left: 20px; top: 180px; width: 40px; height: 40px;
                    background: #ffffff;
                    box-shadow: 60px 0px 0px 0px #ff0000;
                    transition: box-shadow 200ms linear;
                }
                #mismatch.flip {
                    box-shadow: inset 60px 0px 0px 0px #0000ff;
                }
            </style>
            <div id="grow"></div>
            <div id="fromnone"></div>
            <div id="mismatch"></div>"#,
            VIEWPORT,
        );
        let _ = render_frame(&mut host);

        set_attr(&mut host, "grow", "class", "multi");
        set_attr(&mut host, "fromnone", "class", "lit");
        set_attr(&mut host, "mismatch", "class", "flip");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();

        let canvas = render_frame(&mut host);
        // second shadow interpolated halfway: offset-x = 30px (painted over x=50..90), blue at 50% alpha on white
        let second_shadow = pixel_at(&canvas, 70, 40);
        assert!(
            second_shadow[2] > 230 && second_shadow[0] > 90 && second_shadow[0] < 170,
            "second shadow should fade and slide in smoothly, got {second_shadow:?}"
        );
        // none -> shadow halfway: offset-x = 40px (painted over x=60..100), red at 50% alpha on white
        let from_none = pixel_at(&canvas, 80, 120);
        assert!(
            from_none[0] > 230 && from_none[1] > 90 && from_none[1] < 170,
            "none -> box-shadow should interpolate smoothly, got {from_none:?}"
        );
        // inset mismatch switches discretely at 50%: at t=100ms it has switched to inset blue inside x=20..60
        let mismatch_inside = pixel_at(&canvas, 40, 200);
        assert!(
            mismatch_inside[2] > 230 && mismatch_inside[0] < 30,
            "inset mismatch should switch discretely at midpoint, got {mismatch_inside:?}"
        );
    }

    #[test]
    fn keyframes_synthesize_and_interpolate_shorthand_longhand_and_multi_shadows() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                @keyframes lift {
                    to { margin-top: 90px; box-shadow: 0px 0px 0px 0px #ff0000, 80px 0px 0px 0px #00ff00; }
                }
                #card {
                    width: 40px; height: 40px;
                    margin: 10px 20px;
                    background: #ffffff;
                    box-shadow: 0px 0px 0px 0px #ff0000;
                    animation: lift 200ms linear 1;
                }
            </style><div id="card"></div><p id="cx"></p><p id="cy"></p>
            <script>
                const snap = () => {
                    const r = document.getElementById("card").getBoundingClientRect();
                    document.getElementById("cx").textContent = String(r.left);
                    document.getElementById("cy").textContent = String(r.top);
                };
                setInterval(snap, 50);
            </script>"#,
            VIEWPORT,
        );
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        let cx = parse_f32_text(&mut host, "cx");
        let cy = parse_f32_text(&mut host, "cy");
        assert!(
            cy > 40.0 && cy < 60.0 && (cx - 20.0).abs() < 0.5,
            "keyframe should synthesize margin-top from margin shorthand, got ({cx}, {cy})"
        );
        let canvas = render_frame(&mut host);
        let px = pixel_at(&canvas, (cx + 60.0) as u32, (cy + 20.0) as u32);
        assert!(
            px[1] > 230 && px[0] > 90 && px[0] < 170,
            "keyframe multi-item box-shadow should interpolate smoothly, got {px:?}"
        );
    }

    #[test]
    fn border_radius_flex_and_outline_shorthand_longhand_transitions() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                #card {
                    margin: 20px;
                    width: 40px; height: 40px;
                    background: #ffffff;
                    border-radius: 4px;
                    outline: 2px solid #000000;
                    transition: border-top-left-radius 200ms linear, outline-width 200ms linear, outline-color 200ms linear;
                }
                #card.round {
                    border-radius: 24px 4px;
                    outline: 10px solid #ff0000;
                }
                #flex { display: flex; width: 200px }
                #grow { flex: 1 0 0px; height: 20px; transition: flex-grow 200ms linear }
                #grow.big { flex: 3 0 0px }
                #peer { flex: 1 0 0px; height: 20px }
            </style>
            <div id="card"></div>
            <div id="flex"><div id="grow"></div><div id="peer"></div></div>
            <button id="snap">s</button><p id="rad"></p><p id="gw"></p>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    const cs = getComputedStyle(document.getElementById("card"));
                    document.getElementById("rad").textContent = String(parseFloat(cs.borderTopLeftRadius));
                    document.getElementById("gw").textContent = String(document.getElementById("grow").getBoundingClientRect().width);
                });
            </script>"#,
            VIEWPORT,
        );
        let _ = render_frame(&mut host);
        set_attr(&mut host, "card", "class", "round");
        set_attr(&mut host, "grow", "class", "big");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);

        let rad = parse_f32_text(&mut host, "rad");
        let gw = parse_f32_text(&mut host, "gw");
        assert!(rad > 10.0 && rad < 18.0, "mid border-top-left-radius={rad}");
        // halfway flex-grow = 2 vs peer 1 -> 2/3 of 200px = 133.3px (start 100px, end 150px)
        assert!(gw > 118.0 && gw < 142.0, "mid flex-grow width={gw}");

        // halfway outline is 6px wide (x=14..20) and mid-red (#800000) outside #card at x=20..60
        let canvas = render_frame(&mut host);
        let mid_outline = pixel_at(&canvas, 16, 40);
        let outside = pixel_at(&canvas, 11, 40);
        assert!(
            mid_outline[0] > 90
                && mid_outline[0] < 170
                && mid_outline[1] < 15
                && mid_outline[2] < 15,
            "outline shorthand should drive outline-width and outline-color transitions, got {mid_outline:?}"
        );
        assert_eq!(
            outside,
            [255, 255, 255, 255],
            "10px outline should not reach x=11 yet"
        );
    }

    #[test]
    fn animation_longhands_override_shorthand_and_zero_duration_settles() {
        let mut host = open_host(
            r#"<style>
                @keyframes rise { 0% { opacity: 0; margin-top: 80px } }
                body { margin: 0 }
                #longhand {
                    width: 20px; height: 20px;
                    margin-top: 0px;
                    animation-name: rise;
                    animation-duration: 200ms;
                    animation-timing-function: linear;
                }
                #settled {
                    width: 20px; height: 20px;
                    margin-top: 0px;
                    animation: rise 400ms linear;
                    animation-duration: 0s !important;
                }
            </style>
            <div id="longhand"></div>
            <div id="settled"></div>
            <button id="snap">s</button><p id="lt"></p><p id="st"></p>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    document.getElementById("lt").textContent = String(parseFloat(getComputedStyle(document.getElementById("longhand")).marginTop));
                    document.getElementById("st").textContent = String(parseFloat(getComputedStyle(document.getElementById("settled")).marginTop));
                });
            </script>"#,
            VIEWPORT,
        );
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);
        let lt = parse_f32_text(&mut host, "lt");
        let st = parse_f32_text(&mut host, "st");
        assert!(
            lt > 25.0 && lt < 55.0,
            "animation-name + animation-duration longhands should animate, got margin-top={lt}"
        );
        assert!(
            st.abs() < 0.5,
            "animation-duration: 0s !important should suppress shorthand animation, got margin-top={st}"
        );
    }

    #[test]
    fn custom_property_drives_multi_item_box_shadow_transition() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                #wrap { --sh: 0px 0px 0px 0px #ff0000; }
                #wrap.on { --sh: 0px 0px 0px 0px #ff0000, 80px 0px 0px 0px #0000ff; }
                #box {
                    position: absolute; left: 20px; top: 20px; width: 40px; height: 40px;
                    background: #ffffff;
                    box-shadow: var(--sh);
                    transition: box-shadow 200ms linear;
                }
            </style><div id="wrap"><div id="box"></div></div>"#,
            VIEWPORT,
        );
        let _ = render_frame(&mut host);
        set_attr(&mut host, "wrap", "class", "on");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        let canvas = render_frame(&mut host);
        // halfway second shadow is at offset-x = 40px (x=60..100), blue at 50% alpha on white
        let px = pixel_at(&canvas, 80, 40);
        assert!(
            px[2] > 230 && px[0] > 90 && px[0] < 170,
            "var(--sh) multi-item box-shadow should interpolate smoothly, got {px:?}"
        );
    }
}

mod css_cascade_and_selectors {
    use super::*;

    #[test]
    fn supports_all_and_rejects_non_keyword_resets() {
        assert_script_pass(
            r#"<!doctype html><style>
                @layer base { main { width:210px } }
                @supports not (all:revert-layer) { main { width:105px } }
                div { width:73px; all:bogus }
                span { direction:rtl; unicode-bidi:isolate; --token:one; all:initial }
            </style><main><div></div><span></span></main>
            <p id="out"></p><script>
                const css = getComputedStyle(document.querySelector("span"));
                const values = [CSS.supports("all", "revert-layer"), CSS.supports("(all: initial)"),
                    CSS.supports("all", "bogus"), document.querySelector("main").offsetWidth,
                    document.querySelector("div").offsetWidth, css.direction,
                    css.unicodeBidi, css.getPropertyValue("--token").trim()].join();
                document.getElementById("out").textContent =
                    values === "true,true,false,210,73,rtl,isolate,one" ? "PASS" : values;
            </script>"#,
        );
    }

    #[test]
    fn layer_rollback_discards_a_whole_layer_and_repeats_until_a_value_wins() {
        assert_script_pass(
            r#"<!doctype html><style>
                @layer base, theme, app;
                @layer base { div { width:110px; height:12px; --gap:11px; margin:4px 6px } }
                @layer theme {
                    div { width:220px; --gap:22px; margin:10px 12px }
                    .same { width:Revert-Layer; margin-left:revert-layer }
                }
                @layer app {
                    div { width:330px; height:30px; --gap:33px }
                    .same, .chain { width:revert-layer; --gap:revert-layer }
                    .reset { all:revert-layer; height:44px }
                }
                div { width:revert-layer }
            </style><div class="same"></div><div class="chain"></div><div class="reset"></div>
            <p id="out"></p><script>
                const result = () => [...document.querySelectorAll("div")].map(e => {
                    const css = getComputedStyle(e);
                    return [e.offsetWidth, e.offsetHeight, css.getPropertyValue("--gap").trim(), css.marginLeft].join();
                }).join("|");
                const a = result();
                document.querySelector("div").className = "chain";
                const b = result();
                document.getElementById("out").textContent =
                    a === "110,30,22px,6px|220,30,22px,12px|220,44,33px,12px" &&
                    b === "220,30,22px,12px|220,30,22px,12px|220,44,33px,12px" ? "PASS" : a + " " + b;
            </script>"#,
        );
    }

    #[test]
    fn component_rules_roll_back_within_the_tree_that_matched_them() {
        assert_script_pass(
            r#"<!doctype html><style>
                @layer base { x-panel::part(body) {display:block;width:113px;padding:1px 5px} }
                @layer theme { x-panel::part(body) {width:154px;width:revert-layer;padding-left:revert-layer} }
            </style>
            <x-panel><section>Slotted</section></x-panel><p id="out"></p>
            <script>
                const host = document.querySelector("x-panel");
                const root = host.attachShadow({mode:"open"});
                root.innerHTML = '<style>' +
                    '@layer base { :host{display:block;width:318px} div{width:91px} ::slotted(section){width:136px;padding:3px 4px} }' +
                    '@layer theme { :host{width:356px;width:revert-layer} div{width:var(--measure,revert-layer)}' +
                    ' ::slotted(section){width:135px;width:revert-layer;padding-left:revert-layer} }</style>' +
                    '<div>Own</div><div part="body">Part</div><slot></slot>';
                const read = () => [host,root.querySelector("div"),root.querySelector("[part]"),
                    document.querySelector("section")].map(node => node.offsetWidth).join();
                const before = read();
                host.style.setProperty("--measure", "143px");
                const after = read();
                host.style.removeProperty("--measure");
                const again = read();
                document.getElementById("out").textContent =
                    before === "318,91,123,144" && after === "318,143,123,144" && again === before
                        ? "PASS" : [before,after,again].join("/");
            </script>"#,
        );
    }

    #[test]
    fn variable_rollbacks_follow_ancestor_changes_and_keep_independent_layers() {
        assert_script_pass(
            r#"<!doctype html><style>
                @layer base, theme, app;
                @layer base {
                    .wide {width:215px}
                    .narrow {width:115px}
                    section {height:29px; margin:4px 5px}
                    section::before {content:'x';display:inline-block;width:64px}
                }
                @layer theme {
                    section {width:var(--preferred,revert-layer);margin:12px}
                }
                @layer app {
                    section {width:var(--size,var(--other,revert-layer));margin-left:var(--offset,revert-layer)}
                    section::before {width:var(--size,revert-layer)}
                    .reset {all:var(--reset,revert-layer)}
                    .sides {margin:var(--sides,revert-layer)}
                }
            </style><main><section class="wide"></section><section class="narrow" style="width:var(--size,revert-layer)"></section>
                <section class="wide reset"></section><section class="narrow sides"></section></main>
            <p id="out"></p><script>
                const root = document.querySelector("main");
                function check(expected) {
                    const nodes = Array.from(root.children);
                    const values = nodes.map(n => [n.offsetWidth,getComputedStyle(n).marginLeft].join("/"));
                    values.push(getComputedStyle(nodes[0],"::before").width, nodes[2].offsetHeight);
                    if (values.join() !== expected) throw new Error(values.join());
                }
                try {
                    check("215/12px,115/12px,215/12px,115/12px,64px,29");
                    root.style.cssText = "--size:146px;--preferred:135px;--sides:14px 20px;--offset:22px";
                    check("146/22px,146/22px,135/12px,146/20px,146px,29");
                    root.style.cssText = "--preferred:128px";
                    check("128/12px,128/12px,128/12px,128/12px,64px,29");
                    root.removeAttribute("style");
                    check("215/12px,115/12px,215/12px,115/12px,64px,29");
                    document.getElementById("out").textContent = "PASS";
                } catch (e) { document.getElementById("out").textContent = String(e) }
            </script>"#,
        );
    }

    #[test]
    fn variable_revert_restores_custom_properties_and_the_user_agent_style() {
        assert_script_pass(
            r#"<!doctype html><style>
                @layer base { main {--length:123px;} }
                @layer app {
                    main {--length:var(--none,revert-layer);width:var(--length)}
                    span {--absent:var(--none,revert);display:block;display:var(--none,revert)}
                }
            </style><main><span></span></main>
            <p id="out"></p><script>
                const main = document.querySelector("main");
                const span = getComputedStyle(document.querySelector("span"));
                const values = [getComputedStyle(main).getPropertyValue("--length").trim(),
                    main.offsetWidth, span.display, span.getPropertyValue("--absent").trim()].join();
                document.getElementById("out").textContent = values === "123px,123,inline," ? "PASS" : values;
            </script>"#,
        );
    }

    #[test]
    fn important_layer_rollback_and_inline_styles_use_distinct_boundaries() {
        assert_script_pass(
            r#"<!doctype html><style>
                main { width:500px }
                @layer one {
                    div { width:110px }
                    .first { width:revert-layer!important }
                }
                @layer two {
                    .second { width:revert-layer!important }
                    .inline { width:220px!important }
                }
                @layer three { div { width:330px } .second, .first { width:77px!important } }
                div { width:310px; height:39px }
                .reset { width:revert-layer!important }
                .inline { width:90px!important }
                article { display:flex; all:revert-layer }
            </style><main>
                <div class="first"></div><div class="second"></div>
                <div class="inline" style="width:revert-layer!important"></div>
                <div class="reset" style="width:72px"></div>
                <div style="width:90px; all:revert-layer; height:19px"></div>
                <div style="width:91px; width:revert-layer"></div>
                <article></article>
            </main><p id="out"></p><script>
                const sizes = [...document.querySelectorAll("main>*")].map(e => e.offsetWidth+"x"+e.offsetHeight).join();
                document.getElementById("out").textContent =
                    sizes === "500x39,110x39,220x39,330x39,310x19,310x39,500x0" ? "PASS" : sizes;
            </script>"#,
        );
    }

    #[test]
    fn cascade_layers_important_reversal_and_unlayered_precedence() {
        assert_script_pass(
            r#"<style>
                @layer base, theme;
                @layer theme {
                    #t { color: rgb(0, 0, 255); background-color: rgb(0, 0, 255) !important; }
                }
                @layer base {
                    #t { color: rgb(255, 0, 0); background-color: rgb(255, 0, 0) !important; }
                }
                #t { padding-top: 12px; }
                @layer theme { #t { padding-top: 40px; } }
            </style><div id="t"></div><p id="out"></p>
            <script>
                const cs = getComputedStyle(document.getElementById("t"));
                const ok = cs.color === "rgb(0, 0, 255)"
                    && cs.backgroundColor === "rgb(255, 0, 0)"
                    && cs.paddingTop === "12px";
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    color: cs.color, bg: cs.backgroundColor, pt: cs.paddingTop
                });
            </script>"#,
        );
    }

    #[test]
    fn scope_proximity_zero_specificity_and_donut_boundary() {
        assert_script_pass(
            r#"<style>
                @scope (.outer) { p { color: rgb(255, 0, 0); } }
                @scope (.inner) { p { color: rgb(0, 128, 0); } }
                @scope (.card) to (.hole) {
                    > span { font-weight: 700; }
                    & a[href*="a&b"] { padding-left: 14px; }
                }
                span.normal { font-weight: 400; }
            </style>
            <div class="outer"><div class="inner"><p id="near">a</p></div></div>
            <div class="card">
                <span id="in">x</span>
                <span id="spec" class="normal">z</span>
                <a id="amp" href="https://example.com/?a&amp;b=1">link</a>
                <div class="hole"><span id="excluded">y</span></div>
            </div>
            <p id="out"></p>
            <script>
                const near = getComputedStyle(document.getElementById("near")).color;
                const inside = getComputedStyle(document.getElementById("in")).fontWeight;
                const spec = getComputedStyle(document.getElementById("spec")).fontWeight;
                const amp = getComputedStyle(document.getElementById("amp")).paddingLeft;
                const excluded = getComputedStyle(document.getElementById("excluded")).fontWeight;
                const ok = near === "rgb(0, 128, 0)"
                    && inside === "700"
                    && spec === "400"
                    && amp === "14px"
                    && excluded === "400";
                document.getElementById("out").textContent = ok ? "PASS" : `${near}|${inside}|${spec}|${amp}|${excluded}`;
            </script>"#,
        );
    }

    #[test]
    fn specificity_where_is_not_has_and_nth_child_of_selector() {
        assert_script_pass(
            r#"<style>
                :where(#target.a.b) { padding-left: 50px; }
                div { padding-left: 10px; }
                :is(#target, .unused) { padding-right: 22px; }
                .a.b { padding-right: 5px; }
                .parent:has(> .flag) { padding-top: 15px; }
                li:nth-child(2 of .item) { margin-left: 33px; }
            </style>
            <div class="parent"><span class="flag"></span><div id="target" class="a b"></div></div>
            <ul><li class="skip"></li><li class="item" id="i1"></li><li class="skip"></li><li class="item" id="i2"></li></ul>
            <p id="out"></p>
            <script>
                const t = getComputedStyle(document.getElementById("target"));
                const p = getComputedStyle(document.querySelector(".parent"));
                const i1 = getComputedStyle(document.getElementById("i1"));
                const i2 = getComputedStyle(document.getElementById("i2"));
                const ok = t.paddingLeft === "10px"
                    && t.paddingRight === "22px"
                    && p.paddingTop === "15px"
                    && i1.marginLeft === "0px"
                    && i2.marginLeft === "33px";
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    pl: t.paddingLeft, pr: t.paddingRight, pt: p.paddingTop, m1: i1.marginLeft, m2: i2.marginLeft
                });
            </script>"#,
        );
    }

    #[test]
    fn shadow_dom_slotted_part_and_host_selectors() {
        assert_script_pass(
            r#"<style>
                #host::part(badge) { padding-left: 18px; }
            </style>
            <div id="host"><span id="light" class="hi">hello</span></div>
            <p id="out"></p>
            <script>
                const host = document.getElementById("host");
                const shadow = host.attachShadow({ mode: "open" });
                shadow.innerHTML = `<style>
                    :host { display: block; padding-top: 14px; }
                    ::slotted(.hi) { margin-left: 24px; }
                </style><div part="badge" id="b"><slot></slot></div>`;
                const hostPt = getComputedStyle(host).paddingTop;
                const slotMl = getComputedStyle(document.getElementById("light")).marginLeft;
                const badgePl = getComputedStyle(shadow.getElementById("b")).paddingLeft;
                const ok = hostPt === "14px" && slotMl === "24px" && badgePl === "18px";
                document.getElementById("out").textContent = ok ? "PASS" : `${hostPt}|${slotMl}|${badgePl}`;
            </script>"#,
        );
    }
}

mod css_layout_box_flex_grid {
    use super::*;

    #[test]
    fn box_sizing_margin_collapse_and_flow_root_bfc() {
        assert_script_pass(
            r#"<style>
                body { margin: 0 }
                #cb { box-sizing: content-box; width: 100px; padding: 10px; border: 5px solid #000; height: 20px; }
                #bb { box-sizing: border-box; width: 100px; padding: 10px; border: 5px solid #000; height: 40px; }
                #m1 { height: 20px; margin-bottom: 30px; }
                #m2 { height: 20px; margin-top: 15px; }
                #bfc { display: flow-root; }
                #bfc-child { height: 10px; margin-top: 25px; }
            </style>
            <div id="cb"></div><div id="bb"></div>
            <div id="m1"></div><div id="m2"></div>
            <div id="bfc"><div id="bfc-child"></div></div>
            <p id="out"></p>
            <script>
                const cb = document.getElementById("cb").getBoundingClientRect();
                const bb = document.getElementById("bb").getBoundingClientRect();
                const m1 = document.getElementById("m1").getBoundingClientRect();
                const m2 = document.getElementById("m2").getBoundingClientRect();
                const bfc = document.getElementById("bfc").getBoundingClientRect();
                const bfcChild = document.getElementById("bfc-child").getBoundingClientRect();
                const ok = cb.width === 130 && bb.width === 100
                    && Math.abs((m2.top - m1.bottom) - 30) < 0.5
                    && Math.abs((bfcChild.top - bfc.top) - 25) < 0.5;
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    cb: cb.width, bb: bb.width, gap: m2.top - m1.bottom, bfcGap: bfcChild.top - bfc.top
                });
            </script>"#,
        );
    }

    #[test]
    fn flexbox_order_grow_gap_and_alignment() {
        assert_script_pass(
            r#"<style>
                body { margin: 0 }
                #flex { display: flex; width: 220px; height: 80px; gap: 20px; align-items: center; }
                #a { order: 2; flex: 1 0 0px; height: 20px; }
                #b { order: 1; flex: 3 0 0px; height: 40px; }
            </style>
            <div id="flex"><div id="a"></div><div id="b"></div></div>
            <p id="out"></p>
            <script>
                const a = document.getElementById("a").getBoundingClientRect();
                const b = document.getElementById("b").getBoundingClientRect();
                const ok = Math.abs(b.left - 0) < 0.5
                    && Math.abs(b.width - 150) < 0.5
                    && Math.abs(a.left - 170) < 0.5
                    && Math.abs(a.width - 50) < 0.5
                    && Math.abs(a.top - 30) < 0.5
                    && Math.abs(b.top - 20) < 0.5;
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({ a, b });
            </script>"#,
        );
    }

    #[test]
    fn grid_areas_subgrid_and_container_queries() {
        assert_script_pass(
            r#"<style>
                body { margin: 0 }
                #grid {
                    display: grid;
                    grid-template-columns: 60px 1fr 40px;
                    gap: 10px;
                    width: 220px;
                }
                #sub {
                    grid-column: 1 / 4;
                    display: grid;
                    grid-template-columns: subgrid;
                }
                #s1, #s2, #s3 { height: 20px; }
                #cq-host { container-type: inline-size; width: 240px; }
                #cq-box { height: 20px; }
                @container (min-width: 200px) {
                    #cq-box { height: 55px; }
                }
            </style>
            <div id="grid"><div id="sub"><div id="s1"></div><div id="s2"></div><div id="s3"></div></div></div>
            <div id="cq-host"><div id="cq-box"></div></div>
            <p id="out"></p>
            <script>
                const s1 = document.getElementById("s1").getBoundingClientRect();
                const s2 = document.getElementById("s2").getBoundingClientRect();
                const s3 = document.getElementById("s3").getBoundingClientRect();
                const cq = document.getElementById("cq-box").getBoundingClientRect();
                const ok = Math.abs(s1.width - 60) < 0.5
                    && Math.abs(s2.width - 100) < 0.5
                    && Math.abs(s3.width - 40) < 0.5
                    && Math.abs(s2.left - 70) < 0.5
                    && Math.abs(cq.height - 55) < 0.5;
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    s1: s1.width, s2: [s2.left, s2.width], s3: s3.width, cq: cq.height
                });
            </script>"#,
        );
    }

    #[test]
    fn calc_min_max_clamp_aspect_ratio_and_content_visibility() {
        assert_script_pass(
            r#"<style>
                body { margin: 0 }
                #math { width: clamp(60px, calc(100px + 20px), 110px); aspect-ratio: 2 / 1; }
                #cv { content-visibility: hidden; contain-intrinsic-size: 120px 75px; }
                #cv-inner { height: 400px; }
            </style>
            <div id="math"></div>
            <div id="cv"><div id="cv-inner"></div></div>
            <p id="out"></p>
            <script>
                const m = document.getElementById("math").getBoundingClientRect();
                const cv = document.getElementById("cv").getBoundingClientRect();
                const ok = Math.abs(m.width - 110) < 0.5
                    && Math.abs(m.height - 55) < 0.5
                    && Math.abs(cv.height - 75) < 0.5;
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    mw: m.width, mh: m.height, cvh: cv.height
                });
            </script>"#,
        );
    }

    #[test]
    fn sticky_positioning_overflow_scroll_and_z_index_stacking() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                #scroller {
                    position: relative; width: 120px; height: 100px; overflow: auto;
                }
                #pad { height: 60px }
                #sticky { position: sticky; top: 10px; height: 20px; background: #0000ff }
                #tail { height: 240px }
                #under { position: absolute; left: 160px; top: 20px; width: 40px; height: 40px; background: #ff0000; z-index: 1 }
                #over { position: absolute; left: 160px; top: 20px; width: 40px; height: 40px; background: #00aa00; z-index: 5 }
            </style>
            <div id="scroller"><div id="pad"></div><div id="sticky"></div><div id="tail"></div></div>
            <div id="over"></div><div id="under"></div>
            <button id="snap">s</button><p id="sy"></p>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    const sc = document.getElementById("scroller");
                    sc.scrollTop = 100;
                    document.getElementById("sy").textContent = String(document.getElementById("sticky").getBoundingClientRect().top);
                });
            </script>"#,
            VIEWPORT,
        );
        snap(&mut host);
        let sy = parse_f32_text(&mut host, "sy");
        assert!(
            (sy - 10.0).abs() < 0.5,
            "sticky element should clamp at top 10px, got {sy}"
        );
        let canvas = render_frame(&mut host);
        // #over (z-index: 5) appears earlier in DOM but paints above #under (z-index: 1)
        let top_px = pixel_at(&canvas, 180, 40);
        assert_eq!(
            top_px,
            [0, 0xaa, 0, 255],
            "higher z-index should paint on top"
        );
    }
}

mod css_color_svg_transforms {
    use super::*;

    #[test]
    fn css_color_4_and_backface_visibility_render_accurately() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                #mix {
                    position: absolute; left: 10px; top: 10px; width: 40px; height: 40px;
                    background: color-mix(in srgb, #ff0000 50%, #0000ff);
                }
                #hidden-back {
                    position: absolute; left: 70px; top: 10px; width: 40px; height: 40px;
                    background: #00ff00;
                    transform: rotateY(180deg);
                    backface-visibility: hidden;
                }
            </style><div id="mix"></div><div id="hidden-back"></div>"#,
            VIEWPORT,
        );
        let canvas = render_frame(&mut host);
        let mixed = pixel_at(&canvas, 30, 30);
        assert!(
            mixed[0] > 115 && mixed[0] < 140 && mixed[1] < 10 && mixed[2] > 115 && mixed[2] < 140,
            "color-mix red/blue 50% should be purple, got {mixed:?}"
        );
        let back = pixel_at(&canvas, 90, 30);
        assert_eq!(
            back,
            [255, 255, 255, 255],
            "backface-visibility: hidden rotated 180deg should not paint"
        );
    }

    #[test]
    fn svg2_gradients_clip_path_filtered_line_and_dashed_stroke_paint() {
        let mut host = open_host(
            r##"<style>body { margin: 0; background: #ffffff }</style>
            <svg width="200" height="120" viewBox="0 0 200 120">
                <defs>
                    <linearGradient id="g" x1="0" y1="0" x2="1" y2="0">
                        <stop offset="0%" stop-color="#ff0000"/>
                        <stop offset="100%" stop-color="#0000ff"/>
                    </linearGradient>
                    <clipPath id="cp"><rect x="0" y="0" width="50" height="40"/></clipPath>
                    <filter id="idfilter"><feOffset dx="0" dy="0"/></filter>
                </defs>
                <rect x="0" y="0" width="100" height="40" fill="url(#g)" clip-path="url(#cp)"/>
                <line x1="0" y1="70" x2="100" y2="70" stroke="#000000" stroke-width="10" stroke-dasharray="0 0 20 20"/>
                <line x1="10" y1="100" x2="90" y2="100" stroke="#00aa00" stroke-width="8" filter="url(#idfilter)"/>
            </svg>"##,
            VIEWPORT,
        );
        let canvas = render_frame(&mut host);
        // left edge of gradient is red, right side beyond clipPath x=50 stays white
        let grad_left = pixel_at(&canvas, 5, 20);
        assert!(grad_left[0] > 200 && grad_left[2] < 60, "{grad_left:?}");
        let clipped = pixel_at(&canvas, 75, 20);
        assert_eq!(clipped, [255, 255, 255, 255], "clipPath should clip x=75");
        // dashed stroke with leading zeros "0 0 20 20": painted at x=10, gap at x=30, painted at x=50
        assert_eq!(pixel_at(&canvas, 10, 70), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&canvas, 30, 70), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&canvas, 50, 70), [0, 0, 0, 255]);
        // horizontal stroked line with objectBoundingBox filter stays visible
        let line_px = pixel_at(&canvas, 50, 100);
        assert!(
            line_px[1] > 150 && line_px[0] < 20,
            "filtered horizontal line should remain visible, got {line_px:?}"
        );
    }
}

mod dom_ranges_events_traversal {
    use super::*;

    #[test]
    fn dom_tree_mutations_split_text_normalize_and_live_ranges() {
        assert_script_pass(
            r#"<div id="host">hello world</div><p id="out"></p>
            <script>
                const host = document.getElementById("host");
                const first = host.firstChild;
                const range = document.createRange();
                range.setStart(first, 6);
                range.setEnd(first, 11);
                const tail = first.splitText(5);
                const afterSplit = range.toString() === "world" && range.startContainer === tail && range.startOffset === 1;
                host.normalize();
                const afterNorm = host.childNodes.length === 1
                    && range.startContainer === host.firstChild
                    && range.startOffset === 6
                    && range.toString() === "world";
                const extracted = range.extractContents();
                const afterExtract = extracted.textContent === "world" && host.textContent === "hello ";

                const box = document.createElement("div");
                const a = document.createElement("span");
                a.textContent = "A";
                const b = document.createElement("span");
                b.textContent = "B";
                box.append(a, "mid");
                a.after(b);
                b.replaceWith("B2");
                const treeOk = box.textContent === "AB2mid" && !b.isConnected;
                box.replaceChildren("done");
                const ok = afterSplit && afterNorm && afterExtract && treeOk && box.textContent === "done";
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    afterSplit, afterNorm, afterExtract, treeOk, finalText: box.textContent
                });
            </script>"#,
        );
    }

    #[test]
    fn dom_event_dispatch_capture_bubble_once_passive_and_abort_signal() {
        assert_script_pass(
            r#"<div id="outer"><button id="btn">go</button></div><p id="out"></p>
            <script>
                const outer = document.getElementById("outer");
                const btn = document.getElementById("btn");
                const trace = [];
                const controller = new AbortController();
                outer.addEventListener("custom", () => trace.push("outer-cap"), true);
                btn.addEventListener("custom", (e) => {
                    trace.push("btn-passive");
                    e.preventDefault();
                }, { passive: true });
                btn.addEventListener("custom", () => trace.push("btn-once"), { once: true });
                outer.addEventListener("custom", () => trace.push("outer-signal"), { signal: controller.signal });
                outer.addEventListener("custom", () => trace.push("outer-bubble"));

                const ev1 = new CustomEvent("custom", { bubbles: true, cancelable: true });
                const notPrevented = btn.dispatchEvent(ev1);
                controller.abort();
                const ev2 = new CustomEvent("custom", { bubbles: true, cancelable: true });
                btn.dispatchEvent(ev2);

                const expected = "outer-cap,btn-passive,btn-once,outer-signal,outer-bubble,outer-cap,btn-passive,outer-bubble";
                const ok = notPrevented === true && trace.join(",") === expected;
                document.getElementById("out").textContent = ok ? "PASS" : `${notPrevented}|${trace.join(",")}`;
            </script>"#,
        );
    }

    #[test]
    fn selection_direction_extend_and_coalesced_selectionchange() {
        assert_script_pass(
            r#"<p id="p">abcdef</p><p id="out"></p>
            <script>
                let changes = 0;
                document.addEventListener("selectionchange", () => { changes++; });
                const text = document.getElementById("p").firstChild;
                const sel = getSelection();
                sel.setBaseAndExtent(text, 5, text, 2);
                const backward = sel.anchorOffset === 5 && sel.focusOffset === 2 && sel.toString() === "cde";
                sel.extend(text, 1);
                const extended = sel.focusOffset === 1 && sel.toString() === "bcde";
                setTimeout(() => {
                    const ok = backward && extended && changes === 1;
                    document.getElementById("out").textContent = ok ? "PASS" : `${backward}|${extended}|${changes}`;
                }, 0);
            </script>"#,
        );
    }

    #[test]
    fn range_clone_surround_outer_html_and_insert_adjacent_html() {
        assert_script_pass(
            r#"<div id="root"><p id="p">alpha beta gamma</p></div><p id="out"></p>
            <script>
                const p = document.getElementById("p");
                const r = document.createRange();
                r.setStart(p.firstChild, 6);
                r.setEnd(p.firstChild, 10);
                const cloned = r.cloneContents().textContent;
                const mark = document.createElement("strong");
                r.surroundContents(mark);
                const surrounded = p.innerHTML === "alpha <strong>beta</strong> gamma";

                p.insertAdjacentHTML("afterend", "<span id='adj'>tail</span>");
                const adj = document.getElementById("adj");
                adj.outerHTML = "<em id='rep'>done</em>";
                const rootHtml = document.getElementById("root").innerHTML;
                const ok = cloned === "beta"
                    && surrounded
                    && !adj.isConnected
                    && rootHtml.includes("<em id=\"rep\">done</em>");
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    cloned, surrounded, rootHtml
                });
            </script>"#,
        );
    }
}

mod css_logical_properties_and_writing_modes {
    use super::*;

    #[test]
    fn logical_sizing_spacing_borders_inset_and_cascade_order_in_ltr_and_rtl() {
        assert_script_pass(
            r#"<style>
                body { margin: 0 }
                .wrap { position: relative; width: 300px; height: 200px }
                #ltr-box {
                    direction: ltr;
                    box-sizing: content-box;
                    inline-size: 120px;
                    block-size: 50px;
                    min-inline-size: 100px;
                    max-block-size: 40px;
                    margin-inline: 10px 30px;
                    margin-block: 6px 14px;
                    padding-inline: 5px 15px;
                    padding-block: 4px 8px;
                    border-inline: 2px solid #000;
                    border-inline-start-width: 6px;
                    border-block: 3px solid #000;
                }
                #rtl-box {
                    direction: rtl;
                    box-sizing: content-box;
                    inline-size: 120px;
                    block-size: 40px;
                    margin-inline: 10px 30px;
                    padding-inline: 5px 15px;
                    border-inline-start: 6px solid #000;
                    border-inline-end: 2px solid #000;
                }
                #abs-ltr {
                    position: absolute;
                    direction: ltr;
                    inset-inline-start: 20px;
                    inset-block-start: 15px;
                    inline-size: 30px;
                    block-size: 25px;
                }
                #abs-rtl {
                    position: absolute;
                    direction: rtl;
                    inset-inline-start: 20px;
                    inset-block-start: 15px;
                    inline-size: 30px;
                    block-size: 25px;
                }
                #cascade-a { width: 50px; inline-size: 90px; height: 10px }
                #cascade-b { inline-size: 90px; width: 50px; height: 10px }
                #reset-box { width: 80px; inline-size: initial; height: 10px }
                #cv-logical { content-visibility: hidden; contain-intrinsic-inline-size: 110px; contain-intrinsic-block-size: 65px }
            </style>
            <div class="wrap" id="wrap">
                <div id="ltr-box"></div>
                <div id="rtl-box"></div>
                <div id="abs-ltr"></div>
                <div id="abs-rtl"></div>
                <div id="cascade-a"></div>
                <div id="cascade-b"></div>
                <div id="reset-box"></div>
                <div id="cv-logical"></div>
            </div>
            <p id="out"></p>
            <script>
                const wrap = document.getElementById("wrap").getBoundingClientRect();
                const ltr = document.getElementById("ltr-box").getBoundingClientRect();
                const rtl = document.getElementById("rtl-box").getBoundingClientRect();
                const absL = document.getElementById("abs-ltr").getBoundingClientRect();
                const absR = document.getElementById("abs-rtl").getBoundingClientRect();
                const ca = document.getElementById("cascade-a").getBoundingClientRect();
                const cb = document.getElementById("cascade-b").getBoundingClientRect();
                const rst = document.getElementById("reset-box").getBoundingClientRect();
                const cv = document.getElementById("cv-logical").getBoundingClientRect();

                const ltrOk = Math.abs(ltr.left - 10) < 0.5
                    && Math.abs(ltr.top - 6) < 0.5
                    && Math.abs(ltr.width - (120 + 5 + 15 + 6 + 2)) < 0.5
                    && Math.abs(ltr.height - (40 + 4 + 8 + 3 + 3)) < 0.5;
                // rtl swaps inline-start (right) and inline-end (left): left margin is 30
                const rtlOk = Math.abs(rtl.left - 30) < 0.5
                    && Math.abs(rtl.width - (120 + 5 + 15 + 6 + 2)) < 0.5;
                const absOk = Math.abs(absL.left - 20) < 0.5
                    && Math.abs((absL.top - wrap.top) - 15) < 0.5
                    && Math.abs(absR.left - (300 - 20 - 30)) < 0.5
                    && Math.abs((absR.top - wrap.top) - 15) < 0.5;
                const cascadeOk = Math.abs(ca.width - 90) < 0.5
                    && Math.abs(cb.width - 50) < 0.5
                    && Math.abs(rst.width - 300) < 0.5
                    && Math.abs(cv.height - 65) < 0.5;
                const ok = ltrOk && rtlOk && absOk && cascadeOk;
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    ltr: [ltr.left, ltr.top, ltr.width, ltr.height],
                    rtl: [rtl.left, rtl.width],
                    absL: [absL.left, absL.top],
                    absR: [absR.left, absR.top],
                    ca: ca.width, cb: cb.width, rst: rst.width, cv: cv.height
                });
            </script>"#,
        );
    }

    #[test]
    fn logical_border_radius_maps_corners_and_swaps_elliptical_axes_in_vertical_mode() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                #ltr {
                    position: absolute; left: 10px; top: 10px;
                    width: 60px; height: 60px;
                    background: #0000ff;
                    border-start-start-radius: 30px;
                }
                #rtl {
                    position: absolute; left: 90px; top: 10px;
                    direction: rtl;
                    width: 60px; height: 60px;
                    background: #00aa00;
                    border-start-start-radius: 30px;
                }
                #vrl {
                    position: absolute; left: 170px; top: 10px;
                    writing-mode: vertical-rl;
                    inline-size: 60px; block-size: 60px;
                    background: #ff0000;
                    /* inline radius = 40px (vertical), block radius = 10px (horizontal) at top-right */
                    border-start-start-radius: 40px 10px;
                }
            </style><div id="ltr"></div><div id="rtl"></div><div id="vrl"></div>"#,
            VIEWPORT,
        );
        let canvas = render_frame(&mut host);
        // ltr: top-left (12, 12) is rounded out (white), top-right (68, 12) is square blue
        assert_eq!(pixel_at(&canvas, 12, 12), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&canvas, 68, 12), [0, 0, 255, 255]);
        // rtl: top-right (148, 12) is rounded out (white), top-left (92, 12) is square green
        assert_eq!(pixel_at(&canvas, 148, 12), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&canvas, 92, 12), [0, 0xaa, 0, 255]);
        // vertical-rl: start-start is top-right (x=230, y=10) with rx=10, ry=40
        // (228, 18) is outside the rx=10, ry=40 ellipse (and would be inside unswapped rx=40, ry=10)
        // (212, 12) is past rx=10 (and would be outside unswapped rx=40, ry=10)
        assert_eq!(pixel_at(&canvas, 228, 18), [255, 255, 255, 255]);
        assert_eq!(pixel_at(&canvas, 212, 12), [255, 0, 0, 255]);
        // top-left of #vrl is square red
        assert_eq!(pixel_at(&canvas, 172, 12), [255, 0, 0, 255]);
    }

    #[test]
    fn logical_float_clear_and_text_align_follow_direction_and_writing_mode() {
        assert_script_pass(
            r#"<style>
                body { margin: 0 }
                #ltr-c { width: 200px; overflow: hidden }
                #fl-ltr { float: inline-start; width: 40px; height: 20px }
                #cl-ltr { clear: inline-start; height: 15px }
                #rtl-c { direction: rtl; width: 200px; overflow: hidden }
                #fl-rtl { float: inline-start; width: 40px; height: 20px }
                #cl-rtl { clear: inline-start; height: 15px }
                #vrl-c { writing-mode: vertical-rl; inline-size: 140px; block-size: 120px }
                #fl-v { float: inline-end; inline-size: 40px; block-size: 30px }
                #cl-v { clear: inline-end; inline-size: 50px; block-size: 25px }
            </style>
            <div id="ltr-c"><div id="fl-ltr"></div><div id="cl-ltr"></div></div>
            <div id="rtl-c"><div id="fl-rtl"></div><div id="cl-rtl"></div></div>
            <div id="vrl-c"><div id="fl-v"></div><div id="cl-v"></div></div>
            <p id="out"></p>
            <script>
                const flL = document.getElementById("fl-ltr").getBoundingClientRect();
                const clL = document.getElementById("cl-ltr").getBoundingClientRect();
                const flR = document.getElementById("fl-rtl").getBoundingClientRect();
                const clR = document.getElementById("cl-rtl").getBoundingClientRect();
                const vc = document.getElementById("vrl-c").getBoundingClientRect();
                const flV = document.getElementById("fl-v").getBoundingClientRect();
                const clV = document.getElementById("cl-v").getBoundingClientRect();

                const ltrOk = Math.abs(flL.left - 0) < 0.5 && Math.abs(clL.top - 20) < 0.5;
                // rtl float: inline-start sits on the right edge (200 - 40 = 160)
                const rtlOk = Math.abs(flR.left - 160) < 0.5 && clR.top >= flR.bottom - 0.5;
                // vertical-rl float: inline-end sits at the bottom (vc.bottom - 40) and cl-v clears past it leftward
                const vOk = Math.abs(flV.bottom - vc.bottom) < 0.5
                    && clV.right <= flV.left + 0.5;
                const ok = ltrOk && rtlOk && vOk;
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    flL: [flL.left, flL.bottom], clL: clL.top,
                    flR: [flR.left, flR.bottom], clR: clR.top,
                    vc: [vc.left, vc.bottom], flV: [flV.left, flV.bottom], clV: [clV.right, clV.top]
                });
            </script>"#,
        );
    }

    #[test]
    fn writing_mode_vertical_rl_and_lr_block_flow_margin_collapse_and_supports() {
        assert_script_pass(
            r#"<style>
                body { margin: 0 }
                #vrl {
                    writing-mode: vertical-rl;
                    inline-size: 120px;
                    border: 2px solid #000;
                }
                #a { block-size: 30px; inline-size: 60px; margin-block: 10px 20px; margin-inline: auto }
                #b { block-size: 40px; inline-size: 50px; margin-block: 12px 8px }
                #vlr {
                    writing-mode: vertical-lr;
                    inline-size: 100px;
                }
                #c { block-size: 25px; inline-size: 40px }
                #d { block-size: 35px; inline-size: 40px }
                #sup { width: 10px; height: 10px }
                @supports (writing-mode: vertical-rl) and (inline-size: 10px) {
                    #sup { width: 77px }
                }
            </style>
            <div id="vrl"><div id="a"></div><div id="b"></div></div>
            <div id="vlr"><div id="c"></div><div id="d"></div></div>
            <div id="sup"></div>
            <p id="out"></p>
            <script>
                const vrl = document.getElementById("vrl").getBoundingClientRect();
                const a = document.getElementById("a").getBoundingClientRect();
                const b = document.getElementById("b").getBoundingClientRect();
                const c = document.getElementById("c").getBoundingClientRect();
                const d = document.getElementById("d").getBoundingClientRect();
                const sup = document.getElementById("sup").getBoundingClientRect();

                // auto block-size = 10 + 30 + max(20, 12) + 40 + 8 = 108 content + 4 border = 112
                const vrlSizeOk = Math.abs(vrl.width - 112) < 0.5
                    && Math.abs(vrl.height - 124) < 0.5;
                // vertical-rl: #a sits to the right of #b with 20px collapsed gap; #a centered vertically via margin-inline: auto
                const vrlFlowOk = a.left > b.left
                    && Math.abs((a.left - b.right) - 20) < 0.5
                    && Math.abs((a.top - (vrl.top + 2)) - 30) < 0.5;
                // vertical-lr: #c sits to the left of #d
                const vlrOk = Math.abs(c.left - 0) < 0.5
                    && Math.abs(d.left - 25) < 0.5
                    && Math.abs(c.width - 25) < 0.5
                    && Math.abs(d.width - 35) < 0.5;
                const supOk = Math.abs(sup.width - 77) < 0.5;
                const ok = vrlSizeOk && vrlFlowOk && vlrOk && supOk;
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    vrl: [vrl.width, vrl.height],
                    a: [a.left, a.top, a.width, a.height],
                    b: [b.left, b.right, b.width],
                    c: [c.left, c.width], d: [d.left, d.width], sup: sup.width
                });
            </script>"#,
        );
    }

    #[test]
    fn vertical_text_wrapping_and_orientation_paint_pixels() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                #sideways {
                    position: absolute; left: 10px; top: 10px;
                    writing-mode: vertical-rl;
                    text-orientation: sideways;
                    inline-size: 90px;
                    font-size: 16px;
                    line-height: 20px;
                    color: #ff0000;
                }
                #upright {
                    position: absolute; left: 120px; top: 10px;
                    writing-mode: vertical-lr;
                    text-orientation: upright;
                    inline-size: 120px;
                    font-size: 16px;
                    line-height: 22px;
                    color: #0000ff;
                }
            </style>
            <div id="sideways">MMMM MMMM MMMM</div>
            <div id="upright">ABCD</div>
            <button id="snap">s</button><p id="sw"></p><p id="uh"></p>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    document.getElementById("sw").textContent = String(document.getElementById("sideways").getBoundingClientRect().width);
                    document.getElementById("uh").textContent = String(document.getElementById("upright").getBoundingClientRect().height);
                });
            </script>"#,
            VIEWPORT,
        );
        snap(&mut host);
        let sw = parse_f32_text(&mut host, "sw");
        let uh = parse_f32_text(&mut host, "uh");
        // three wrapped vertical columns of 20px line-height => width >= 40px
        assert!(
            sw >= 40.0,
            "wrapped vertical text should span multiple columns, got width={sw}"
        );
        assert!(
            (uh - 120.0).abs() < 0.5,
            "upright container inline-size should be 120px, got {uh}"
        );

        let canvas = render_frame(&mut host);
        let mut red_pixels = 0_usize;
        for y in 10..100 {
            for x in 10..(10 + sw.ceil() as u32).min(115) {
                let px = pixel_at(&canvas, x, y);
                if px[0] > 180 && px[1] < 100 && px[2] < 100 {
                    red_pixels += 1;
                }
            }
        }
        assert!(
            red_pixels >= 20,
            "sideways vertical text should paint red glyph pixels inside column, got {red_pixels}"
        );

        let mut blue_top = 0_usize;
        let mut blue_lower = 0_usize;
        for y in 10..42 {
            for x in 120..150 {
                let px = pixel_at(&canvas, x, y);
                if px[2] > 180 && px[0] < 100 && px[1] < 100 {
                    blue_top += 1;
                }
            }
        }
        for y in 42..90 {
            for x in 120..150 {
                let px = pixel_at(&canvas, x, y);
                if px[2] > 180 && px[0] < 100 && px[1] < 100 {
                    blue_lower += 1;
                }
            }
        }
        assert!(
            blue_top >= 8 && blue_lower >= 8,
            "upright text should stack glyphs vertically across Y, got top={blue_top} lower={blue_lower}"
        );
    }

    #[test]
    fn flexbox_respects_vertical_writing_mode_rtl_wrap_and_gaps() {
        assert_script_pass(
            r#"<style>
                body { margin: 0 }
                #vrl-row {
                    display: flex;
                    writing-mode: vertical-rl;
                    flex-wrap: wrap;
                    inline-size: 90px;
                    column-gap: 10px;
                    row-gap: 6px;
                }
                #vrl-row > div { inline-size: 40px; block-size: 20px }
                #vlr-row {
                    display: flex;
                    writing-mode: vertical-lr;
                    flex-wrap: wrap;
                    inline-size: 90px;
                    row-gap: 6px;
                }
                #vlr-row > div { inline-size: 40px; block-size: 20px }
                #vrl-col {
                    display: flex;
                    writing-mode: vertical-rl;
                    flex-direction: column;
                    inline-size: 50px;
                    row-gap: 8px;
                }
                #vrl-col > div { block-size: 30px; inline-size: 50px }
                #rtl-flex {
                    display: flex;
                    direction: rtl;
                    width: 100px;
                    column-gap: 10px;
                }
                #rtl-flex > div { width: 30px; height: 20px }
            </style>
            <div id="vrl-row"><div id="vr1"></div><div id="vr2"></div><div id="vr3"></div></div>
            <div id="vlr-row"><div id="vl1"></div><div id="vl2"></div><div id="vl3"></div></div>
            <div id="vrl-col"><div id="vc1"></div><div id="vc2"></div></div>
            <div id="rtl-flex"><div id="rf1"></div><div id="rf2"></div></div>
            <p id="out"></p>
            <script>
                const vr1 = document.getElementById("vr1").getBoundingClientRect();
                const vr2 = document.getElementById("vr2").getBoundingClientRect();
                const vr3 = document.getElementById("vr3").getBoundingClientRect();
                const vl1 = document.getElementById("vl1").getBoundingClientRect();
                const vl3 = document.getElementById("vl3").getBoundingClientRect();
                const vc1 = document.getElementById("vc1").getBoundingClientRect();
                const vc2 = document.getElementById("vc2").getBoundingClientRect();
                const rf1 = document.getElementById("rf1").getBoundingClientRect();
                const rf2 = document.getElementById("rf2").getBoundingClientRect();

                // vrl-row: vr1 and vr2 stack vertically (40 + 10 + 40 = 90); vr3 wraps to the left by 20 + 6 = 26
                const vrlRowOk = Math.abs((vr2.top - vr1.bottom) - 10) < 0.5
                    && Math.abs(vr1.left - vr2.left) < 0.5
                    && Math.abs((vr1.left - vr3.right) - 6) < 0.5
                    && Math.abs(vr3.top - vr1.top) < 0.5;
                // vlr-row: vl3 wraps to the right of vl1
                const vlrRowOk = Math.abs((vl3.left - vl1.right) - 6) < 0.5;
                // vrl-col: column main axis runs right-to-left
                const vrlColOk = Math.abs((vc1.left - vc2.right) - 8) < 0.5;
                // rtl-flex: rf1 sits at right edge (100 - 30 = 70), rf2 at 70 - 10 - 30 = 30
                const rtlFlexOk = Math.abs(rf1.left - 70) < 0.5
                    && Math.abs(rf2.left - 30) < 0.5;
                const ok = vrlRowOk && vlrRowOk && vrlColOk && rtlFlexOk;
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    vr1: [vr1.left, vr1.top, vr1.bottom],
                    vr2: [vr2.left, vr2.top],
                    vr3: [vr3.left, vr3.right, vr3.top],
                    vl1: [vl1.left, vl1.right], vl3: vl3.left,
                    vc1: vc1.left, vc2: vc2.right,
                    rf1: rf1.left, rf2: rf2.left
                });
            </script>"#,
        );
    }

    #[test]
    fn grid_respects_vertical_writing_mode_and_rtl() {
        assert_script_pass(
            r#"<style>
                body { margin: 0 }
                #vrl-grid {
                    display: grid;
                    writing-mode: vertical-rl;
                    grid-template-columns: 40px 60px;
                    grid-template-rows: 30px 50px;
                    column-gap: 10px;
                    row-gap: 8px;
                }
                #vlr-grid {
                    display: grid;
                    writing-mode: vertical-lr;
                    grid-template-columns: 30px 30px;
                    grid-template-rows: 25px 45px;
                    row-gap: 5px;
                }
                #rtl-grid {
                    display: grid;
                    direction: rtl;
                    width: 110px;
                    grid-template-columns: 40px 60px;
                    column-gap: 10px;
                }
                #rtl-grid > div { height: 20px }
            </style>
            <div id="vrl-grid"><div id="g1"></div><div id="g2"></div><div id="g3"></div><div id="g4"></div></div>
            <div id="vlr-grid"><div id="l1"></div><div id="l2"></div><div id="l3"></div><div id="l4"></div></div>
            <div id="rtl-grid"><div id="r1"></div><div id="r2"></div></div>
            <p id="out"></p>
            <script>
                const vg = document.getElementById("vrl-grid").getBoundingClientRect();
                const g1 = document.getElementById("g1").getBoundingClientRect();
                const g2 = document.getElementById("g2").getBoundingClientRect();
                const g3 = document.getElementById("g3").getBoundingClientRect();
                const g4 = document.getElementById("g4").getBoundingClientRect();
                const l1 = document.getElementById("l1").getBoundingClientRect();
                const l3 = document.getElementById("l3").getBoundingClientRect();
                const r1 = document.getElementById("r1").getBoundingClientRect();
                const r2 = document.getElementById("r2").getBoundingClientRect();

                // vrl-grid: columns along Y (40, 60 + 10 gap = 110 height), rows right-to-left along X (30, 50 + 8 gap = 88 width)
                const vrlOk = Math.abs(vg.width - 88) < 0.5
                    && Math.abs(vg.height - 110) < 0.5
                    && Math.abs(g1.width - 30) < 0.5 && Math.abs(g1.height - 40) < 0.5
                    && Math.abs(g2.height - 60) < 0.5 && Math.abs((g2.top - g1.bottom) - 10) < 0.5
                    && Math.abs(g3.width - 50) < 0.5 && Math.abs((g1.left - g3.right) - 8) < 0.5
                    && Math.abs(g4.left - g3.left) < 0.5 && Math.abs(g4.top - g2.top) < 0.5;
                // vlr-grid: row 2 (l3) sits to the right of row 1 (l1)
                const vlrOk = Math.abs((l3.left - l1.right) - 5) < 0.5;
                // rtl-grid: col 1 (40px) sits at right (x=70..110), col 2 (60px) sits at left (x=0..60)
                const rtlOk = Math.abs(r1.left - 70) < 0.5 && Math.abs(r2.left - 0) < 0.5;
                const ok = vrlOk && vlrOk && rtlOk;
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    vg: [vg.width, vg.height],
                    g1: [g1.left, g1.top, g1.width, g1.height],
                    g2: [g2.left, g2.top, g2.height],
                    g3: [g3.left, g3.right, g3.width],
                    l1: l1.right, l3: l3.left, r1: r1.left, r2: r2.left
                });
            </script>"#,
        );
    }

    #[test]
    fn logical_properties_drive_transitions_and_keyframes_across_directions() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0 }
                @keyframes slide-in {
                    from { margin-inline-start: 0px }
                    to { margin-inline-start: 80px }
                }
                #ltr-tr {
                    inline-size: 40px; block-size: 20px;
                    transition: inline-size 200ms linear;
                }
                #ltr-tr.go { width: 120px }
                #vrl-tr {
                    writing-mode: vertical-rl;
                    inline-size: 40px; block-size: 20px;
                    transition: inline-size 200ms linear;
                }
                #vrl-tr.go { inline-size: 120px }
                #rtl-kf {
                    direction: rtl;
                    width: 200px;
                }
                #rtl-inner {
                    width: 40px; height: 20px;
                    margin-inline-start: 0px;
                    animation: slide-in 200ms linear forwards;
                }
            </style>
            <div id="ltr-tr"></div>
            <div id="vrl-tr"></div>
            <div id="rtl-kf"><div id="rtl-inner"></div></div>
            <button id="snap">s</button><p id="lw"></p><p id="vh"></p><p id="rx"></p>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    document.getElementById("lw").textContent = String(document.getElementById("ltr-tr").getBoundingClientRect().width);
                    document.getElementById("vh").textContent = String(document.getElementById("vrl-tr").getBoundingClientRect().height);
                    document.getElementById("rx").textContent = String(parseFloat(getComputedStyle(document.getElementById("rtl-inner")).marginRight));
                });
            </script>"#,
            VIEWPORT,
        );
        set_attr(&mut host, "ltr-tr", "class", "go");
        set_attr(&mut host, "vrl-tr", "class", "go");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);

        let lw = parse_f32_text(&mut host, "lw");
        let vh = parse_f32_text(&mut host, "vh");
        let rmr = parse_f32_text(&mut host, "rx");
        assert!(
            lw > 65.0 && lw < 95.0,
            "inline-size -> width transition should be mid-flight, got {lw}"
        );
        assert!(
            vh > 65.0 && vh < 95.0,
            "vertical-rl inline-size transition should animate height, got {vh}"
        );
        assert!(
            rmr > 25.0 && rmr < 55.0,
            "rtl @keyframes margin-inline-start should animate margin-right (~40px), got {rmr}"
        );
    }

    #[test]
    fn border_none_flex_calc_and_sticky_subgrid_transform_transition_interaction() {
        let mut host = open_host(
            r#"<style>
                body { margin: 0; background: #ffffff }
                #bnone {
                    width: 40px; height: 20px;
                    border: none;
                    transition: border-top-width 200ms linear;
                }
                #bnone.on { border: 8px solid #000000 }
                #bhidden {
                    width: 40px; height: 20px;
                    border-top: hidden;
                    transition: border-top-width 200ms linear;
                }
                #bhidden.on { border-top: 8px solid #000000 }
                #flex-host { display: flex; width: 200px }
                #fcalc { flex: 0 0 calc(50% - 10px); height: 10px }
                #scroller {
                    position: relative;
                    width: 240px;
                    height: 120px;
                    overflow: auto;
                }
                #grid {
                    display: grid;
                    grid-template-columns: 50px 1fr 40px;
                    column-gap: 10px;
                    width: 220px;
                }
                #spacer { grid-column: 1 / 4; height: 60px }
                #sticky-sub {
                    grid-column: 1 / 4;
                    position: sticky;
                    inset-block-start: 10px;
                    display: grid;
                    grid-template-columns: subgrid;
                }
                #cell-a, #cell-b, #cell-c { height: 20px }
                #card {
                    background: #00aa00;
                    transform: translateX(0px);
                    transition: transform 200ms linear;
                }
                #card.shift { transform: translateX(40px) }
                #tail { grid-column: 1 / 4; height: 220px }
            </style>
            <div id="bnone"></div>
            <div id="bhidden"></div>
            <div id="flex-host"><div id="fcalc"></div></div>
            <div id="scroller">
                <div id="grid">
                    <div id="spacer"></div>
                    <div id="sticky-sub">
                        <div id="cell-a"></div>
                        <div id="cell-b"><div id="card" style="height:20px"></div></div>
                        <div id="cell-c"></div>
                    </div>
                    <div id="tail"></div>
                </div>
            </div>
            <button id="snap">s</button>
            <p id="btw"></p><p id="bhw"></p><p id="fcw"></p><p id="st"></p><p id="cbw"></p><p id="cl"></p>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    const sc = document.getElementById("scroller");
                    sc.scrollTop = 90;
                    document.getElementById("btw").textContent = String(parseFloat(getComputedStyle(document.getElementById("bnone")).borderTopWidth));
                    document.getElementById("bhw").textContent = String(parseFloat(getComputedStyle(document.getElementById("bhidden")).borderTopWidth));
                    document.getElementById("fcw").textContent = String(document.getElementById("fcalc").getBoundingClientRect().width);
                    const sr = sc.getBoundingClientRect();
                    const sub = document.getElementById("sticky-sub").getBoundingClientRect();
                    document.getElementById("st").textContent = String(sub.top - sr.top);
                    const cb = document.getElementById("cell-b").getBoundingClientRect();
                    document.getElementById("cbw").textContent = String(cb.width);
                    const card = document.getElementById("card").getBoundingClientRect();
                    document.getElementById("cl").textContent = String(card.left - cb.left);
                });
            </script>"#,
            VIEWPORT,
        );
        set_attr(&mut host, "bnone", "class", "on");
        set_attr(&mut host, "bhidden", "class", "on");
        set_attr(&mut host, "card", "class", "shift");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);

        let btw = parse_f32_text(&mut host, "btw");
        let bhw = parse_f32_text(&mut host, "bhw");
        let fcw = parse_f32_text(&mut host, "fcw");
        let st = parse_f32_text(&mut host, "st");
        let cbw = parse_f32_text(&mut host, "cbw");
        let cl = parse_f32_text(&mut host, "cl");
        // border: none/hidden -> 8px solid transitions 0px -> 8px (mid ~4px, below 4.8px, not 5.5px)
        assert!(
            btw > 2.5 && btw < 4.8,
            "border: none must start from 0px (mid ~4px), got {btw}"
        );
        assert!(
            bhw > 2.5 && bhw < 4.8,
            "border-top: hidden must start from 0px (mid ~4px), got {bhw}"
        );
        assert!(
            (fcw - 90.0).abs() < 0.5,
            "flex: 0 0 calc(50% - 10px) in 200px host should be 90px, got {fcw}"
        );
        assert!(
            (st - 10.0).abs() < 0.5,
            "sticky subgrid should clamp at inset-block-start: 10px, got {st}"
        );
        // outer grid tracks: 50px + 10px + 1fr(110px) + 10px + 40px = 220px
        assert!(
            (cbw - 110.0).abs() < 0.5,
            "subgrid middle track should inherit 110px, got {cbw}"
        );
        assert!(
            cl > 12.0 && cl < 28.0,
            "transform transition inside sticky subgrid should sit mid-way (~20px), got {cl}"
        );
    }
}

mod css_compositing_and_blending {
    use super::*;

    fn assert_rgb_near(actual: [u8; 4], expected: [u8; 3], tol: u8, label: &str) {
        for i in 0..3 {
            assert!(
                actual[i].abs_diff(expected[i]) <= tol,
                "{label}: channel {i} expected {}, got {} (full pixel {actual:?})",
                expected[i],
                actual[i]
            );
        }
    }

    fn channel_u8(v: f32) -> u8 {
        (v.clamp(0.0, 1.0) * 255.0).round() as u8
    }

    #[test]
    fn mix_blend_mode_separable_modes_match_w3c_formulas() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: rgb(180, 90, 40); }
            .tile {
                position: absolute;
                top: 0;
                width: 24px;
                height: 24px;
                background: rgb(60, 200, 140);
            }
            .m0  { left: 0px;   mix-blend-mode: multiply; }
            .m1  { left: 24px;  mix-blend-mode: screen; }
            .m2  { left: 48px;  mix-blend-mode: overlay; }
            .m3  { left: 72px;  mix-blend-mode: darken; }
            .m4  { left: 96px;  mix-blend-mode: lighten; }
            .m5  { left: 120px; mix-blend-mode: color-dodge; }
            .m6  { left: 144px; mix-blend-mode: color-burn; }
            .m7  { left: 168px; mix-blend-mode: hard-light; }
            .m8  { left: 192px; mix-blend-mode: soft-light; }
            .m9  { left: 216px; mix-blend-mode: difference; }
            .m10 { left: 240px; mix-blend-mode: exclusion; }
            .edge-black { position: absolute; top: 40px; left: 0; width: 24px; height: 24px; background: rgb(0, 0, 0); }
            .edge-dodge { position: absolute; top: 40px; left: 0; width: 24px; height: 24px; background: rgb(255, 255, 255); mix-blend-mode: color-dodge; }
            .edge-white { position: absolute; top: 40px; left: 32px; width: 24px; height: 24px; background: rgb(255, 255, 255); }
            .edge-burn  { position: absolute; top: 40px; left: 32px; width: 24px; height: 24px; background: rgb(0, 0, 0); mix-blend-mode: color-burn; }
        </style></head><body>
            <div class="tile m0"></div>
            <div class="tile m1"></div>
            <div class="tile m2"></div>
            <div class="tile m3"></div>
            <div class="tile m4"></div>
            <div class="tile m5"></div>
            <div class="tile m6"></div>
            <div class="tile m7"></div>
            <div class="tile m8"></div>
            <div class="tile m9"></div>
            <div class="tile m10"></div>
            <div class="edge-black"></div>
            <div class="edge-dodge"></div>
            <div class="edge-white"></div>
            <div class="edge-burn"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        let b = [180.0_f32 / 255.0, 90.0 / 255.0, 40.0 / 255.0];
        let s = [60.0_f32 / 255.0, 200.0 / 255.0, 140.0 / 255.0];
        let expected_tile = |f: fn(f32, f32) -> f32| -> [u8; 3] {
            [
                channel_u8(f(b[0], s[0])),
                channel_u8(f(b[1], s[1])),
                channel_u8(f(b[2], s[2])),
            ]
        };

        let cases: [(&str, u32, [u8; 3]); 11] = [
            ("multiply", 12, expected_tile(|b, s| b * s)),
            ("screen", 36, expected_tile(|b, s| b + s - b * s)),
            (
                "overlay",
                60,
                expected_tile(|b, s| {
                    if b <= 0.5 {
                        2.0 * b * s
                    } else {
                        1.0 - 2.0 * (1.0 - b) * (1.0 - s)
                    }
                }),
            ),
            ("darken", 84, expected_tile(f32::min)),
            ("lighten", 108, expected_tile(f32::max)),
            (
                "color-dodge",
                132,
                expected_tile(|b, s| (b / (1.0 - s)).min(1.0)),
            ),
            (
                "color-burn",
                156,
                expected_tile(|b, s| 1.0 - ((1.0 - b) / s).min(1.0)),
            ),
            (
                "hard-light",
                180,
                expected_tile(|b, s| {
                    if s <= 0.5 {
                        2.0 * b * s
                    } else {
                        1.0 - 2.0 * (1.0 - b) * (1.0 - s)
                    }
                }),
            ),
            (
                "soft-light",
                204,
                expected_tile(|b, s| {
                    if s <= 0.5 {
                        b - (1.0 - 2.0 * s) * b * (1.0 - b)
                    } else {
                        let d = if b <= 0.25 {
                            ((16.0 * b - 12.0) * b + 4.0) * b
                        } else {
                            b.sqrt()
                        };
                        b + (2.0 * s - 1.0) * (d - b)
                    }
                }),
            ),
            ("difference", 228, expected_tile(|b, s| (b - s).abs())),
            ("exclusion", 252, expected_tile(|b, s| b + s - 2.0 * b * s)),
        ];

        for (name, x, want) in cases {
            assert_rgb_near(pixel_at(&canvas, x, 12), want, 1, name);
        }
        // spec edge cases: color-dodge(0, 1) == 0 and color-burn(1, 0) == 1
        assert_rgb_near(pixel_at(&canvas, 12, 52), [0, 0, 0], 0, "color-dodge(0,1)");
        assert_rgb_near(
            pixel_at(&canvas, 44, 52),
            [255, 255, 255],
            0,
            "color-burn(1,0)",
        );
    }

    #[test]
    fn mix_blend_mode_hsl_non_separable_and_alpha_compositing() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: rgb(40, 120, 200); }
            .tile {
                position: absolute;
                top: 0;
                width: 30px;
                height: 30px;
                background: rgb(220, 80, 40);
            }
            .hue { left: 0px; mix-blend-mode: hue; }
            .sat { left: 30px; mix-blend-mode: saturation; }
            .col { left: 60px; mix-blend-mode: color; }
            .lum { left: 90px; mix-blend-mode: luminosity; }
            .semi {
                position: absolute;
                top: 40px;
                left: 0;
                width: 30px;
                height: 30px;
                background: rgba(255, 0, 0, 0.5);
                mix-blend-mode: screen;
            }
        </style></head><body>
            <div class="tile hue"></div>
            <div class="tile sat"></div>
            <div class="tile col"></div>
            <div class="tile lum"></div>
            <div class="semi"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        let lum = |c: [f32; 3]| 0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2];
        let sat = |c: [f32; 3]| c[0].max(c[1]).max(c[2]) - c[0].min(c[1]).min(c[2]);
        let clip_color = |mut c: [f32; 3]| {
            let l = lum(c);
            let n = c[0].min(c[1]).min(c[2]);
            let x = c[0].max(c[1]).max(c[2]);
            if n < 0.0 {
                for ch in &mut c {
                    *ch = l + ((*ch - l) * l) / (l - n);
                }
            }
            if x > 1.0 {
                for ch in &mut c {
                    *ch = l + ((*ch - l) * (1.0 - l)) / (x - l);
                }
            }
            c
        };
        let set_lum = |c: [f32; 3], l: f32| {
            let d = l - lum(c);
            clip_color([c[0] + d, c[1] + d, c[2] + d])
        };
        let set_sat = |c: [f32; 3], s: f32| {
            let mut order = [0usize, 1, 2];
            order.sort_by(|&a, &b| c[a].total_cmp(&c[b]));
            let [min_i, mid_i, max_i] = order;
            let mut out = [0.0; 3];
            if c[max_i] > c[min_i] {
                out[mid_i] = ((c[mid_i] - c[min_i]) * s) / (c[max_i] - c[min_i]);
                out[max_i] = s;
            }
            out
        };
        let to_u8 = |c: [f32; 3]| [channel_u8(c[0]), channel_u8(c[1]), channel_u8(c[2])];

        let cb = [40.0 / 255.0, 120.0 / 255.0, 200.0 / 255.0];
        let cs = [220.0 / 255.0, 80.0 / 255.0, 40.0 / 255.0];

        assert_rgb_near(
            pixel_at(&canvas, 15, 15),
            to_u8(set_lum(set_sat(cs, sat(cb)), lum(cb))),
            1,
            "hue",
        );
        assert_rgb_near(
            pixel_at(&canvas, 45, 15),
            to_u8(set_lum(set_sat(cb, sat(cs)), lum(cb))),
            1,
            "saturation",
        );
        assert_rgb_near(
            pixel_at(&canvas, 75, 15),
            to_u8(set_lum(cs, lum(cb))),
            1,
            "color",
        );
        assert_rgb_near(
            pixel_at(&canvas, 105, 15),
            to_u8(set_lum(cb, lum(cs))),
            1,
            "luminosity",
        );

        // screen(cb=[40,120,200]/255, cs=[1,0,0]) = [1, 120/255, 200/255]; at alpha 0.5 -> [148, 120, 200]
        assert_rgb_near(
            pixel_at(&canvas, 15, 55),
            [148, 120, 200],
            2,
            "semi-transparent screen",
        );
    }

    #[test]
    fn isolation_isolate_blocks_descendant_blend_and_creates_stacking_context() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: rgb(255, 0, 0); }
            .box { position: absolute; top: 10px; width: 40px; height: 40px; }
            .auto { left: 10px; isolation: auto; }
            .iso-clear { left: 60px; isolation: isolate; }
            .iso-green { left: 110px; isolation: isolate; background: rgb(0, 255, 0); }
            .blend { width: 40px; height: 40px; background: rgb(255, 255, 255); mix-blend-mode: difference; }
            .stack { position: absolute; top: 70px; left: 10px; width: 40px; height: 40px; isolation: isolate; background: rgb(0, 0, 255); }
            .neg { position: relative; z-index: -1; width: 40px; height: 40px; background: rgb(255, 255, 0); }
        </style></head><body>
            <div class="box auto"><div class="blend"></div></div>
            <div class="box iso-clear"><div class="blend"></div></div>
            <div class="box iso-green"><div class="blend"></div></div>
            <div class="stack"><div class="neg"></div></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        // under isolation: auto, white difference red -> cyan (0, 255, 255)
        assert_rgb_near(
            pixel_at(&canvas, 25, 25),
            [0, 255, 255],
            1,
            "isolation auto",
        );
        // under transparent isolation: isolate, child blends against transparent -> white (255, 255, 255)
        assert_rgb_near(
            pixel_at(&canvas, 75, 25),
            [255, 255, 255],
            1,
            "isolation isolate transparent",
        );
        // under green isolation: isolate, child blends against green -> magenta (255, 0, 255)
        assert_rgb_near(
            pixel_at(&canvas, 125, 25),
            [255, 0, 255],
            1,
            "isolation isolate with own bg",
        );
        // isolation: isolate creates a stacking context so z-index: -1 paints above its blue background
        assert_rgb_near(
            pixel_at(&canvas, 25, 85),
            [255, 255, 0],
            1,
            "isolation stacking context",
        );
    }

    #[test]
    fn mix_blend_mode_interacts_with_transform_opacity_filter_and_supports() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: rgb(200, 100, 50); }
            .t {
                position: absolute; top: 10px; left: 10px; width: 30px; height: 30px;
                background: rgb(255, 255, 255);
                transform: translateX(20px);
                mix-blend-mode: difference;
            }
            .o {
                position: absolute; top: 10px; left: 80px; width: 30px; height: 30px;
                background: rgb(255, 255, 255);
                opacity: 0.5;
                mix-blend-mode: difference;
            }
            .f {
                position: absolute; top: 10px; left: 130px; width: 30px; height: 30px;
                background: rgb(0, 0, 0);
                filter: invert(1);
                mix-blend-mode: difference;
            }
            #sup-ok, #sup-bad { width: 10px; height: 10px; }
            @supports (mix-blend-mode: multiply) and (isolation: isolate) {
                #sup-ok { width: 77px; }
            }
            @supports (mix-blend-mode: bogus) {
                #sup-bad { width: 99px; }
            }
        </style></head><body>
            <div class="t"></div>
            <div class="o"></div>
            <div class="f"></div>
            <div id="sup-ok"></div>
            <div id="sup-bad"></div>
            <div id="out"></div>
            <script>
                document.getElementById('out').textContent =
                    document.getElementById('sup-ok').getBoundingClientRect().width + ',' +
                    document.getElementById('sup-bad').getBoundingClientRect().width;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        // transform moves .t from x=10..40 to x=30..60; difference(white, [200,100,50]) = [55,155,205]
        assert_rgb_near(
            pixel_at(&canvas, 15, 25),
            [200, 100, 50],
            1,
            "uncovered before transform",
        );
        assert_rgb_near(
            pixel_at(&canvas, 45, 25),
            [55, 155, 205],
            2,
            "transformed difference",
        );
        // opacity 0.5 difference blends halfway between backdrop [200,100,50] and [55,155,205] -> [128,128,128]
        assert_rgb_near(
            pixel_at(&canvas, 95, 25),
            [128, 128, 128],
            2,
            "opacity difference",
        );
        // black inverted to white, then difference with [200,100,50] -> [55,155,205]
        assert_rgb_near(
            pixel_at(&canvas, 145, 25),
            [55, 155, 205],
            2,
            "filtered difference",
        );
        assert_eq!(text_of(&mut host, "out"), "77,10");
    }
}

mod css_anchor_positioning {
    use super::*;

    fn rects_script(ids: &[&str]) -> String {
        let mut lines = String::from("<div id=\"out\"></div><script>const p = [];");
        for id in ids {
            lines.push_str(&format!(
                "const r_{id} = document.getElementById('{id}').getBoundingClientRect();\
                 p.push('{id}:' + Math.round(r_{id}.left) + ',' + Math.round(r_{id}.top) + ',' + Math.round(r_{id}.width) + ',' + Math.round(r_{id}.height));"
            ));
        }
        lines.push_str("document.getElementById('out').textContent = p.join(';');</script>");
        lines
    }

    #[test]
    fn anchor_function_sides_calc_and_fallback_values() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            #a {{ position: absolute; left: 100px; top: 60px; width: 80px; height: 40px; anchor-name: --a; }}
            #b {{ position: absolute; left: 220px; top: 140px; width: 60px; height: 30px; anchor-name: --b; }}
            #t1 {{
                position: absolute; position-anchor: --a;
                top: calc(anchor(bottom) + 8px);
                left: anchor(left);
                width: 50px; height: 20px;
            }}
            #t2 {{
                position: absolute; position-anchor: --a;
                bottom: calc(anchor(top) + 6px);
                right: anchor(outside);
                width: 40px; height: 20px;
            }}
            #t3 {{
                position: absolute; position-anchor: --a;
                top: anchor(25%);
                left: anchor(center);
                width: 20px; height: 10px;
            }}
            #t4 {{
                position: absolute;
                top: anchor(--a bottom);
                left: anchor(--b right);
                width: 30px; height: 15px;
            }}
            #t5 {{
                position: absolute;
                top: anchor(--missing bottom, 42px);
                left: anchor(--a top, 17px);
                width: 20px; height: 20px;
            }}
            #t6 {{
                position: absolute; position-anchor: --a;
                top: anchor(inside);
                bottom: anchor(inside);
                left: anchor(start);
                width: 10px;
            }}
        </style></head><body>
            <div id="a"></div><div id="b"></div>
            <div id="t1"></div><div id="t2"></div><div id="t3"></div>
            <div id="t4"></div><div id="t5"></div><div id="t6"></div>
            {}
        </body></html>"#,
            rects_script(&["t1", "t2", "t3", "t4", "t5", "t6"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // a=(100,60,80,40) right=180 bottom=100; b=(220,140,60,30) right=280
        // t1: left=100, top=108
        // t2: right outside=a.left=100 -> x=60; bottom=top+6 -> y=60-6-20=34
        // t3: left=center=140, top=60+0.25*40=70
        // t4: top=a.bottom=100, left=b.right=280
        // t5: missing fallback top=42, wrong-axis fallback left=17
        // t6: top=60, bottom=100 -> height=40, left=100
        assert_eq!(
            text_of(&mut host, "out"),
            "t1:100,108,50,20;t2:60,34,40,20;t3:140,70,20,10;t4:280,100,30,15;t5:17,42,20,20;t6:100,60,10,40"
        );
    }

    #[test]
    fn anchor_size_function_dimensions_calc_and_fallback() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            #a {{ position: absolute; left: 20px; top: 30px; width: 120px; height: 50px; anchor-name: --a; }}
            #s1 {{
                position: absolute; position-anchor: --a;
                left: 20px; top: 90px;
                width: anchor-size(width);
                height: anchor-size(height);
            }}
            #s2 {{
                position: absolute;
                left: 20px; top: 150px;
                width: calc(anchor-size(--a inline) * 0.5 + 10px);
                height: min(anchor-size(--a block), 35px);
            }}
            #s3 {{
                position: absolute;
                left: 20px; top: 200px;
                width: anchor-size(--missing width, 64px);
                height: anchor-size(--a);
            }}
        </style></head><body>
            <div id="a"></div>
            <div id="s1"></div><div id="s2"></div><div id="s3"></div>
            {}
        </body></html>"#,
            rects_script(&["s1", "s2", "s3"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // s1: 120x50; s2: (120*0.5+10)=70 x min(50,35)=35; s3: fallback 64 x implicit height 50
        assert_eq!(
            text_of(&mut host, "out"),
            "s1:20,90,120,50;s2:20,150,70,35;s3:20,200,64,50"
        );
    }

    #[test]
    fn anchor_scope_isolates_repeated_components_and_tree_order() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            .card {{ position: relative; width: 180px; height: 80px; anchor-scope: --btn; }}
            #c1 {{ position: absolute; left: 10px; top: 10px; }}
            #c2 {{ position: absolute; left: 200px; top: 10px; }}
            .btn {{ position: absolute; width: 40px; height: 20px; anchor-name: --btn; }}
            #b1 {{ left: 15px; top: 10px; }}
            #b2 {{ left: 50px; top: 30px; }}
            .tip {{ position: absolute; position-anchor: --btn; top: anchor(bottom); left: anchor(left); width: 30px; height: 15px; }}
            #dup1 {{ position: absolute; left: 10px; top: 150px; width: 30px; height: 20px; anchor-name: --dup; }}
            #dup2 {{ position: absolute; left: 90px; top: 180px; width: 30px; height: 20px; anchor-name: --dup; }}
            #dup_tip {{ position: absolute; position-anchor: --dup; top: anchor(bottom); left: anchor(left); width: 20px; height: 10px; }}
            #scoped_all {{ anchor-scope: all; }}
            #hidden_anchor {{ position: absolute; left: 300px; top: 200px; width: 20px; height: 20px; anchor-name: --secret; }}
            #leak_tip {{ position: absolute; left: anchor(--secret left, 5px); top: anchor(--secret bottom, 250px); width: 10px; height: 10px; }}
        </style></head><body>
            <div id="c1" class="card">
                <div id="b1" class="btn"></div>
                <div id="t1" class="tip"></div>
            </div>
            <div id="c2" class="card">
                <div id="b2" class="btn"></div>
                <div id="t2" class="tip"></div>
            </div>
            <div id="dup1"></div>
            <div id="dup2"></div>
            <div id="dup_tip"></div>
            <div id="scoped_all"><div id="hidden_anchor"></div></div>
            <div id="leak_tip"></div>
            {}
        </body></html>"#,
            rects_script(&["t1", "t2", "dup_tip", "leak_tip"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // t1 sees b1 inside c1: c1(10,10)+b1(15,10,40,20) -> (25, 40)
        // t2 sees b2 inside c2: c2(200,10)+b2(50,30,40,20) -> (250, 60)
        // dup_tip sees last --dup (#dup2 at 90,180,30,20) -> (90, 200)
        // leak_tip cannot see --secret inside anchor-scope: all -> fallback (5, 250)
        assert_eq!(
            text_of(&mut host, "out"),
            "t1:25,40,30,15;t2:250,60,30,15;dup_tip:90,200,20,10;leak_tip:5,250,10,10"
        );
    }

    #[test]
    fn position_area_grid_single_and_two_keywords_and_default_alignment() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            #a {{ position: absolute; left: 150px; top: 120px; width: 100px; height: 40px; anchor-name: --a; }}
            .p {{ position: absolute; position-anchor: --a; width: 60px; height: 20px; }}
            #p_top {{ position-area: top; }}
            #p_bot {{ position-area: bottom span-right; }}
            #p_left {{ position-area: left; }}
            #p_tl {{ position-area: top left; }}
            #p_log {{ position-area: block-end inline-start; }}
            #p_ac {{ position: absolute; position-anchor: --a; top: anchor(bottom); justify-self: anchor-center; width: 40px; height: 20px; }}
        </style></head><body>
            <div id="a"></div>
            <div id="p_top" class="p"></div>
            <div id="p_bot" class="p"></div>
            <div id="p_left" class="p"></div>
            <div id="p_tl" class="p"></div>
            <div id="p_log" class="p"></div>
            <div id="p_ac"></div>
            {}
        </body></html>"#,
            rects_script(&["p_top", "p_bot", "p_left", "p_tl", "p_log", "p_ac"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // a=(150,120,100,40), center=(200,140), right=250, bottom=160
        // p_top (top span-all): y=120-20=100, x=200-30=170
        // p_bot (bottom span-right): y=160, x=150 (start of span-right)
        // p_left (left span-all): x=150-60=90, y=140-10=130
        // p_tl (top left): x=150-60=90, y=120-20=100
        // p_log (block-end inline-start = bottom left): x=150-60=90, y=160
        // p_ac: y=160, justify-self: anchor-center -> x=200-20=180
        assert_eq!(
            text_of(&mut host, "out"),
            "p_top:170,100,60,20;p_bot:150,160,60,20;p_left:90,130,60,20;p_tl:90,100,60,20;p_log:90,160,60,20;p_ac:180,160,40,20"
        );
    }

    #[test]
    fn position_try_fallbacks_flip_block_inline_and_start() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            #near_bottom {{ position: absolute; left: 100px; top: 260px; width: 60px; height: 30px; anchor-name: --nb; }}
            #flip_b {{
                position: absolute; position-anchor: --nb;
                top: calc(anchor(bottom) + 6px);
                left: anchor(left);
                width: 60px; height: 40px;
                position-try-fallbacks: flip-block;
            }}
            #near_right {{ position: absolute; left: 360px; top: 100px; width: 30px; height: 30px; anchor-name: --nr; }}
            #flip_i {{
                position: absolute; position-anchor: --nr;
                position-area: right;
                margin-left: 5px;
                width: 50px; height: 30px;
                position-try-fallbacks: flip-inline;
            }}
            #corner {{ position: absolute; left: 360px; top: 260px; width: 30px; height: 30px; anchor-name: --cr; }}
            #flip_both {{
                position: absolute; position-anchor: --cr;
                position-area: bottom right;
                width: 50px; height: 40px;
                position-try-fallbacks: flip-block, flip-inline, flip-block flip-inline;
            }}
            #near_top {{ position: absolute; left: 50px; top: 10px; width: 40px; height: 20px; anchor-name: --nt; }}
            #flip_s {{
                position: absolute; position-anchor: --nt;
                position-area: top span-right;
                width: 80px; height: 40px;
                position-try-fallbacks: flip-start;
            }}
            #too_big {{
                position: absolute; position-anchor: --nb;
                top: anchor(bottom);
                left: anchor(left);
                width: 60px; height: 500px;
                position-try-fallbacks: flip-block;
            }}
        </style></head><body>
            <div id="near_bottom"></div><div id="flip_b"></div>
            <div id="near_right"></div><div id="flip_i"></div>
            <div id="corner"></div><div id="flip_both"></div>
            <div id="near_top"></div><div id="flip_s"></div>
            <div id="too_big"></div>
            {}
        </body></html>"#,
            rects_script(&["flip_b", "flip_i", "flip_both", "flip_s", "too_big"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // flip_b: base top=296+40=336 overflows 300 -> flips to bottom=anchor(top)+6 -> y=260-6-40=214, x=100
        // flip_i: base right (x=390+5+50 overflows 400) -> flips to left with margin-right:5 -> x=360-5-50=305, y=100
        // flip_both: base bottom right overflows both -> flip-block flip-inline -> top left: x=360-50=310, y=260-40=220
        // flip_s: top span-right (80x40) overflows top (y=10<40) -> flip-start swaps to left span-bottom (40x80): x=50-40=10, y=10, w=40, h=80
        // too_big: neither base nor flip fits -> reverts to base (top=290, left=100)
        assert_eq!(
            text_of(&mut host, "out"),
            "flip_b:100,214,60,40;flip_i:305,100,50,30;flip_both:310,220,50,40;flip_s:10,10,40,80;too_big:100,290,60,500"
        );
    }

    #[test]
    fn position_try_at_rule_combined_tactics_and_inline_area() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            @position-try --custom {{
                top: 999px;
            }}
            @position-try --custom {{
                top: auto;
                bottom: anchor(top);
                width: 90px;
                height: 25px;
                left: 5px !important;
            }}
            #a {{ position: absolute; left: 100px; top: 260px; width: 60px; height: 30px; anchor-name: --a; }}
            #t_rule {{
                position: absolute; position-anchor: --a;
                top: anchor(bottom); left: anchor(left);
                width: 60px; height: 50px;
                position-try: --custom;
            }}
            #b {{ position: absolute; left: 20px; top: 260px; width: 40px; height: 30px; anchor-name: --b; }}
            #t_area {{
                position: absolute; position-anchor: --b;
                position-area: bottom span-right;
                width: 80px; height: 40px;
                position-try-fallbacks: top span-right;
            }}
        </style></head><body>
            <div id="a"></div><div id="t_rule"></div>
            <div id="b"></div><div id="t_area"></div>
            {}
        </body></html>"#,
            rects_script(&["t_rule", "t_area"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // last @position-try --custom wins, ignores !important left: 5px (keeps base left=100), sets bottom: anchor(top) & 90x25 -> (100, 235, 90, 25)
        // t_area overflows bottom -> inline area fallback top span-right -> (20, 220, 80, 40)
        assert_eq!(
            text_of(&mut host, "out"),
            "t_rule:100,235,90,25;t_area:20,220,80,40"
        );
    }

    #[test]
    fn position_try_order_selects_largest_fitting_imcb() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            #a {{ position: absolute; left: 300px; top: 210px; width: 40px; height: 30px; anchor-name: --a; }}
            #most_h {{
                position: absolute; position-anchor: --a;
                position-area: bottom;
                width: 40px; height: 30px;
                position-try: most-height flip-block;
            }}
            #most_w {{
                position: absolute; position-anchor: --a;
                position-area: right;
                width: 40px; height: 30px;
                position-try: most-width flip-inline;
            }}
        </style></head><body>
            <div id="a"></div><div id="most_h"></div><div id="most_w"></div>
            {}
        </body></html>"#,
            rects_script(&["most_h", "most_w"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // a=(300,210,40,30) inside 400x300
        // below height=60 fits 30, above height=210 so most-height picks above (y=180)
        // right width=60 fits 40, left width=300 so most-width picks left (x=260)
        assert_eq!(
            text_of(&mut host, "out"),
            "most_h:300,180,40,30;most_w:260,210,40,30"
        );
    }

    #[test]
    fn anchor_positioning_tracks_scroll_and_triggers_fallback_flip() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #scroller {
                position: relative;
                width: 240px;
                height: 200px;
                overflow: auto;
            }
            #spacer_top { height: 120px; }
            #anchor { width: 80px; height: 30px; margin-left: 20px; anchor-name: --scroll-a; }
            #spacer_bot { height: 400px; }
            #tip {
                position: fixed;
                position-anchor: --scroll-a;
                position-area: top span-right;
                width: 80px;
                height: 40px;
                position-try-fallbacks: flip-block;
            }
        </style></head><body>
            <div id="scroller">
                <div id="spacer_top"></div>
                <div id="anchor"></div>
                <div id="spacer_bot"></div>
            </div>
            <div id="tip"></div>
            <div id="out"></div>
            <script>
                function snap() {
                    const a = document.getElementById('anchor').getBoundingClientRect();
                    const t = document.getElementById('tip').getBoundingClientRect();
                    return Math.round(a.top) + '/' + Math.round(t.left) + ',' + Math.round(t.top);
                }
                const s0 = snap();
                document.getElementById('scroller').scrollTop = 50;
                const s1 = snap();
                document.getElementById('scroller').scrollTop = 100;
                const s2 = snap();
                document.getElementById('out').textContent = s0 + '|' + s1 + '|' + s2;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // scrollTop=0: anchor.top=120 -> tip above at (20, 80)
        // scrollTop=50: anchor.top=70 -> tip tracks scroll above at (20, 30)
        // scrollTop=100: anchor.top=20 (<40px tip height) -> flips below to (20, 50)
        assert_eq!(text_of(&mut host, "out"), "120/20,80|70/20,30|20/20,50");
    }

    #[test]
    fn anchor_positioning_chained_anchors_and_position_visibility() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: rgb(255, 255, 255); }
            #a { position: absolute; left: 20px; top: 20px; width: 50px; height: 30px; anchor-name: --a; }
            #b {
                position: absolute; position-anchor: --a;
                left: anchor(right); top: anchor(top);
                width: 40px; height: 30px;
                anchor-name: --b;
            }
            #c {
                position: absolute; position-anchor: --b;
                left: anchor(right); top: anchor(bottom);
                width: 30px; height: 20px;
            }
            #hide_missing {
                position: absolute; position-anchor: --nope;
                left: 10px; top: 100px; width: 30px; height: 30px;
                background: rgb(255, 0, 0);
                position-visibility: anchors-valid;
            }
            #hide_overflow {
                position: absolute; position-anchor: --a;
                left: 380px; top: 100px; width: 50px; height: 30px;
                background: rgb(0, 0, 255);
                position-visibility: no-overflow;
            }
            #scroller { position: absolute; left: 10px; top: 160px; width: 100px; height: 60px; overflow: auto; }
            #in_scroll { height: 20px; margin-top: 200px; anchor-name: --off; }
            #hide_offscreen {
                position: fixed; position-anchor: --off;
                left: 200px; top: 160px; width: 30px; height: 30px;
                background: rgb(0, 200, 0);
                position-visibility: anchors-visible;
            }
        </style></head><body>
            <div id="a"></div><div id="b"></div><div id="c"></div>
            <div id="hide_missing"></div>
            <div id="hide_overflow"></div>
            <div id="scroller"><div id="in_scroll"></div></div>
            <div id="hide_offscreen"></div>
            <div id="out"></div>
            <script>
                const b = document.getElementById('b').getBoundingClientRect();
                const c = document.getElementById('c').getBoundingClientRect();
                document.getElementById('out').textContent =
                    Math.round(b.left) + ',' + Math.round(b.top) + ';' +
                    Math.round(c.left) + ',' + Math.round(c.top);
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // b chains off a(20,20,50,30) -> (70, 20); c chains off b(70,20,40,30) -> (110, 50)
        assert_eq!(text_of(&mut host, "out"), "70,20;110,50");
        // all three visibility-hidden boxes must leave white background untouched
        assert_eq!(&pixel_at(&canvas, 25, 115)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 390, 115)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 215, 175)[..3], &[255, 255, 255]);
    }

    #[test]
    fn anchor_positioning_supports_queries_and_pixel_rendering() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: rgb(255, 255, 255); }
            #a { position: absolute; left: 40px; top: 50px; width: 60px; height: 30px; background: rgb(0, 0, 255); anchor-name: --a; }
            #tip {
                position: absolute; position-anchor: --a;
                top: calc(anchor(bottom) + 10px);
                left: anchor(left);
                width: anchor-size(width);
                height: 20px;
                background: rgb(255, 0, 0);
            }
            #ok, #bad1, #bad2 { width: 10px; height: 10px; }
            @supports (anchor-name: --x) and (anchor-scope: all) and (position-anchor: --x)
                and (position-area: top span-right) and (position-try-fallbacks: flip-block)
                and (position-try-order: most-height) and (position-visibility: anchors-visible)
                and (top: calc(anchor(bottom) + 4px)) and (width: anchor-size(width)) {
                #ok { width: 88px; }
            }
            @supports (width: anchor(bottom)) {
                #bad1 { width: 99px; }
            }
            @supports (position-area: top bottom) {
                #bad2 { width: 99px; }
            }
        </style></head><body>
            <div id="a"></div><div id="tip"></div>
            <div id="ok"></div><div id="bad1"></div><div id="bad2"></div>
            <div id="out"></div>
            <script>
                document.getElementById('out').textContent =
                    document.getElementById('ok').getBoundingClientRect().width + ',' +
                    document.getElementById('bad1').getBoundingClientRect().width + ',' +
                    document.getElementById('bad2').getBoundingClientRect().width;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        assert_eq!(text_of(&mut host, "out"), "88,10,10");
        // anchor blue at (40..100, 50..80), white gap at y=85, red tip at (40..100, 90..110)
        assert_eq!(&pixel_at(&canvas, 70, 65)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 70, 85)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 70, 100)[..3], &[255, 0, 0]);
    }

    #[test]
    fn anchor_positioning_vertical_writing_mode_and_named_tactic_combo() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            @position-try --wider {{
                width: 80px;
                height: 30px;
            }}
            #v_cb {{
                position: relative;
                width: 240px;
                height: 200px;
                writing-mode: vertical-rl;
            }}
            #va {{
                position: absolute;
                left: 190px;
                top: 40px;
                width: 40px;
                height: 50px;
                anchor-name: --va;
            }}
            #vt {{
                position: absolute;
                position-anchor: --va;
                position-area: block-start inline-start;
                width: 30px;
                height: 40px;
                position-try-fallbacks: flip-block;
            }}
            #a2 {{ position: absolute; left: 100px; top: 260px; width: 60px; height: 30px; anchor-name: --a2; }}
            #combo {{
                position: absolute; position-anchor: --a2;
                top: anchor(bottom); left: anchor(left);
                width: 40px; height: 40px;
                position-try-fallbacks: --wider flip-block;
            }}
        </style></head><body>
            <div id="v_cb"><div id="va"></div><div id="vt"></div></div>
            <div id="a2"></div><div id="combo"></div>
            {}
        </body></html>"#,
            rects_script(&["vt", "combo"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // in vertical-rl, block-start is right (230..240, only 10px wide so 30px overflows)
        // flip-block flips across block axis (horizontal) to block-end left of va (190-30=160), inline-start top (40-40=0)
        // combo: --wider sets 80x30 and keeps top: anchor(bottom) (overflows 300), then flip-block flips to bottom: anchor(top) -> y=260-30=230, w=80, h=30
        assert_eq!(
            text_of(&mut host, "out"),
            "vt:160,0,30,40;combo:100,230,80,30"
        );
    }
}

mod css_multicol_and_paged_media {
    use super::*;

    fn rects_script(ids: &[&str]) -> String {
        let list = ids
            .iter()
            .map(|id| format!("\"{id}\""))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            r#"<div id="out"></div><script>
            const ids = [{list}];
            document.getElementById("out").textContent = ids.map(id => {{
                const r = document.getElementById(id).getBoundingClientRect();
                return id + ":" + [r.x, r.y, r.width, r.height].map(Math.round).join(",");
            }}).join(";");
        </script>"#
        )
    }

    #[test]
    fn multicol_column_count_width_gap_and_shorthand_pseudo_algorithm() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            #mc_count {{ width: 320px; column-count: 3; column-gap: 10px; }}
            #mc_width {{ width: 320px; column-width: 100px; column-gap: 10px; }}
            #mc_both {{ width: 320px; columns: 150px 4; column-gap: 20px; }}
            #mc_norm {{ width: 216px; font-size: 16px; columns: 2; }}
            .cell {{ height: 20px; }}
        </style></head><body>
            <div id="mc_count">
                <div id="c1" class="cell"></div>
                <div id="c2" class="cell"></div>
                <div id="c3" class="cell"></div>
            </div>
            <div id="mc_width">
                <div id="w1" class="cell"></div>
                <div id="w2" class="cell"></div>
                <div id="w3" class="cell"></div>
            </div>
            <div id="mc_both">
                <div id="b1" class="cell"></div>
                <div id="b2" class="cell"></div>
            </div>
            <div id="mc_norm">
                <div id="n1" class="cell"></div>
                <div id="n2" class="cell"></div>
            </div>
            <div id="sup"></div>
            {}
            <script>
                document.getElementById("sup").textContent = [
                    CSS.supports("column-count", "3"),
                    CSS.supports("column-width", "120px"),
                    CSS.supports("columns", "150px 3"),
                    CSS.supports("column-rule", "2px dashed red"),
                    CSS.supports("column-span", "all"),
                    CSS.supports("column-fill", "balance"),
                    CSS.supports("break-inside", "avoid"),
                    CSS.supports("break-before", "page"),
                    CSS.supports("column-count", "0")
                ].join(",");
            </script>
        </body></html>"#,
            rects_script(&["c1", "c2", "c3", "w1", "w2", "w3", "b1", "b2", "n1", "n2"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // mc_count: 320px, 3 cols, 10px gap -> col_w = 100, xs = 0, 110, 220
        // mc_width: floor((320+10)/(100+10)) = 3 cols -> col_w = 100
        // mc_both: min(4, floor((320+20)/(150+20))) = 2 cols -> col_w = 150, xs = 0, 170
        // mc_norm: column-gap normal = 1em = 16px -> col_w = 100, xs = 0, 116
        assert_eq!(
            text_of(&mut host, "out"),
            "c1:0,0,100,20;c2:110,0,100,20;c3:220,0,100,20;w1:0,20,100,20;w2:110,20,100,20;w3:220,20,100,20;b1:0,40,150,20;b2:170,40,150,20;n1:0,60,100,20;n2:116,60,100,20"
        );
        assert_eq!(
            text_of(&mut host, "sup"),
            "true,true,true,true,true,true,true,true,false"
        );
    }

    #[test]
    fn multicol_balanced_fill_vs_auto_fill_and_line_splitting() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            #bal {{ width: 220px; column-count: 2; column-gap: 20px; column-fill: balance; }}
            #bal .row {{ height: 20px; }}
            #auto {{ width: 220px; height: 60px; column-count: 2; column-gap: 20px; column-fill: auto; }}
            #auto .row {{ height: 20px; }}
            #prose {{ width: 220px; column-count: 2; column-gap: 20px; font-size: 16px; line-height: 20px; }}
        </style></head><body>
            <div id="bal">
                <div id="ba1" class="row"></div>
                <div id="ba2" class="row"></div>
                <div id="ba3" class="row"></div>
                <div id="ba4" class="row"></div>
            </div>
            <div id="auto">
                <div id="au1" class="row"></div>
                <div id="au2" class="row"></div>
                <div id="au3" class="row"></div>
                <div id="au4" class="row"></div>
            </div>
            <div id="prose">
                <p id="p1">alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma</p>
            </div>
            {}
            <div id="rects"></div>
            <script>
                const p = document.getElementById("p1");
                const rs = p.getClientRects();
                const xs = Array.from(rs).map(r => Math.round(r.x));
                document.getElementById("rects").textContent = rs.length + ":" + xs.join(",");
            </script>
        </body></html>"#,
            rects_script(&[
                "bal", "ba1", "ba2", "ba3", "ba4", "au1", "au2", "au3", "au4"
            ])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // balanced: 4x20px across 2 cols -> 2 per col, container height 40
        // auto (height 60): fills col 0 with 3x20=60, spills 4th item to col 1 at x=120, y=40
        assert_eq!(
            text_of(&mut host, "out"),
            "bal:0,0,220,40;ba1:0,0,100,20;ba2:0,20,100,20;ba3:120,0,100,20;ba4:120,20,100,20;au1:0,40,100,20;au2:0,60,100,20;au3:0,80,100,20;au4:120,40,100,20"
        );
        // multi-line paragraph splits across col 0 (x=0) and col 1 (x=120)
        assert_eq!(text_of(&mut host, "rects"), "2:0,120");
    }

    #[test]
    fn multicol_column_span_all_and_column_rule_pixels() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            body {{ background: #ffffff; }}
            #mc {{
                width: 220px;
                column-count: 2;
                column-gap: 20px;
                column-rule: 4px solid #ff0000;
            }}
            .item {{ height: 30px; background: #0000ff; }}
            #span {{ column-span: all; height: 24px; background: #00ff00; }}
        </style></head><body>
            <div id="mc">
                <div id="t1" class="item"></div>
                <div id="t2" class="item"></div>
                <div id="span"></div>
                <div id="b1" class="item"></div>
                <div id="b2" class="item"></div>
            </div>
            {}
        </body></html>"#,
            rects_script(&["mc", "t1", "t2", "span", "b1", "b2"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let canvas = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "mc:0,0,220,84;t1:0,0,100,30;t2:120,0,100,30;span:0,30,220,24;b1:0,54,100,30;b2:120,54,100,30"
        );
        // gap is x=100..120, centered 4px red rule spans x=108..112
        // rule paints in top segment (y=15) and bottom segment (y=68), not across green spanner (y=42)
        assert_eq!(&pixel_at(&canvas, 110, 15)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 104, 15)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 110, 42)[..3], &[0, 255, 0]);
        assert_eq!(&pixel_at(&canvas, 110, 68)[..3], &[255, 0, 0]);
    }

    #[test]
    fn multicol_fragmentation_break_inside_before_and_after() {
        let html = format!(
            r#"<!doctype html><html><head><style>
            * {{ margin: 0; padding: 0; box-sizing: border-box; }}
            #mc1 {{ width: 220px; column-count: 2; column-gap: 20px; }}
            #a {{ height: 20px; }}
            #b {{ height: 20px; break-before: column; }}
            #c {{ height: 20px; }}
            #mc2 {{ width: 220px; column-count: 2; column-gap: 20px; font-size: 16px; line-height: 20px; }}
            #lead {{ height: 40px; }}
            #card {{ break-inside: avoid; }}
            #mc3 {{ width: 220px; height: 50px; column-count: 2; column-gap: 20px; column-fill: auto; }}
            #filler {{ height: 25px; }}
            #heading {{ height: 20px; break-after: avoid; }}
            #body {{ height: 20px; }}
        </style></head><body>
            <div id="mc1">
                <div id="a"></div>
                <div id="b"></div>
                <div id="c"></div>
            </div>
            <div id="mc2">
                <div id="lead"></div>
                <p id="card">one two three four five six seven eight nine ten eleven twelve</p>
            </div>
            <div id="mc3">
                <div id="filler"></div>
                <div id="heading"></div>
                <div id="body"></div>
            </div>
            {}
            <div id="card_count"></div>
            <script>
                document.getElementById("card_count").textContent = String(
                    document.getElementById("card").getClientRects().length
                );
            </script>
        </body></html>"#,
            rects_script(&["a", "b", "c", "lead", "card", "heading", "body"])
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // mc1: break-before: column sends b and c to col 1 (x=120)
        // mc2: card has break-inside: avoid so it stays whole in col 1 (1 client rect, x=120)
        // mc3: heading (20) + body (20) won't fit after filler (25) inside 50px height, break-after: avoid moves both to col 1 (x=120)
        assert_eq!(text_of(&mut host, "card_count"), "1");
        let out = text_of(&mut host, "out");
        assert!(
            out.contains("a:0,0,100,20;b:120,0,100,20;c:120,20,100,20"),
            "{out}"
        );
        assert!(out.contains("card:120,40,100,"), "{out}");
        assert!(
            out.contains("heading:120,") && out.contains("body:120,"),
            "{out}"
        );
    }

    #[test]
    fn paged_media_at_page_size_margins_first_and_left_right() {
        let css = r#"
            @page { size: A4; margin: 20mm; background: #ffffff; }
            @page :first { margin: 0px; }
            @page :left { margin-left: 30px; margin-right: 10px; }
            @page :right { margin-left: 10px; margin-right: 30px; }
            @media print {
                .screen-only { display: none; }
                .box { height: 200px; background: #00aa44; }
            }
            @media screen {
                .box { height: 10px; }
            }
        "#;
        let sheet = Stylesheet::parse(css).expect("stylesheet should parse");
        let fallback = Size {
            width: 500.0,
            height: 700.0,
        };
        let (s0, m0) = sheet.page_geometry(0, fallback);
        let (s1, m1) = sheet.page_geometry(1, fallback);
        let (s2, m2) = sheet.page_geometry(2, fallback);
        // a4 = 210mm x 297mm at 96dpi
        let expected_w = 210.0 * 96.0 / 25.4;
        let expected_h = 297.0 * 96.0 / 25.4;
        assert!((s0.width - expected_w).abs() < 0.2, "{s0:?}");
        assert!((s0.height - expected_h).abs() < 0.2, "{s0:?}");
        assert_eq!(s0, s1);
        assert_eq!(s1, s2);
        // page 0 matches :first (higher specificity than :right) -> margin 0 on all sides
        assert_eq!(m0, [0.0, 0.0, 0.0, 0.0]);
        // page 1 is :left (margin-left 30, margin-right 10), page 2 is :right (margin-left 10, margin-right 30)
        assert!(
            (m1[3] - 30.0).abs() < 0.1 && (m1[1] - 10.0).abs() < 0.1,
            "{m1:?}"
        );
        assert!(
            (m2[3] - 10.0).abs() < 0.1 && (m2[1] - 30.0).abs() < 0.1,
            "{m2:?}"
        );

        // verify letter landscape and pixel-rendered page margins under paginate()
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div class="screen-only" style="height:500px">hidden in print</div>
                <div class="box"></div>
            </body></html>"#,
        )
        .expect("doc");
        let print_sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @media print {
                @page { size: 200px 160px; margin: 20px; background: #ffffff; }
                @page :first { margin-top: 30px; }
                .screen-only { display: none; }
                .box { width: 160px; height: 100px; background: #ff0000; }
            }
            "#,
        )
        .expect("print sheet");
        let pages = LayoutDocument::paginate(&doc, &print_sheet, fallback);
        assert_eq!(pages.len(), 1);
        assert_eq!(
            pages[0].viewport,
            Size {
                width: 200.0,
                height: 160.0
            }
        );
        let canvas = pages[0].paint();
        // top 30px margin is white, content starts at (20, 30) in red
        assert_eq!(&pixel_at(&canvas, 50, 10)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 10, 50)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 50, 50)[..3], &[255, 0, 0]);
    }

    #[test]
    fn paged_media_fragmentation_break_inside_avoid_and_forced_breaks() {
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div id="p1" class="block"></div>
                <div id="avoid" class="tall-avoid"></div>
                <div id="chap" class="chapter"></div>
                <div id="named" class="wide"></div>
            </body></html>"#,
        )
        .expect("doc");
        let sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 200px 120px; margin: 10px; background: #ffffff; }
            @page wide { size: 300px 120px; margin: 10px; background: #eeeeee; }
            .block { width: 180px; height: 60px; background: #ff0000; }
            .tall-avoid { width: 180px; height: 70px; background: #0000ff; break-inside: avoid; }
            .chapter { width: 180px; height: 40px; background: #00aa00; break-before: page; }
            .wide { width: 180px; height: 40px; background: #aa00aa; page: wide; }
            "#,
        )
        .expect("sheet");
        let pages = LayoutDocument::paginate(
            &doc,
            &sheet,
            Size {
                width: 200.0,
                height: 120.0,
            },
        );
        // page 0: #p1 (60px) fits in 100px content area; #avoid (70px, break-inside: avoid) moves to page 1
        // page 1: #avoid (70px); #chap has break-before: page -> moves to page 2
        // page 2: #chap (40px); #named switches to named page "wide" -> moves to page 3 (300x120)
        assert_eq!(pages.len(), 4);
        assert_eq!(
            pages[0].viewport,
            Size {
                width: 200.0,
                height: 120.0
            }
        );
        assert_eq!(
            pages[3].viewport,
            Size {
                width: 300.0,
                height: 120.0
            }
        );

        let c0 = pages[0].paint();
        let c1 = pages[1].paint();
        let c2 = pages[2].paint();
        let c3 = pages[3].paint();
        assert_eq!(&pixel_at(&c0, 50, 30)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&c0, 50, 85)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&c1, 50, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&c2, 50, 30)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&c3, 50, 30)[..3], &[170, 0, 170]);
        assert_eq!(&pixel_at(&c3, 250, 30)[..3], &[238, 238, 238]);
    }
}

mod css_counter_style_and_markers {
    use super::*;

    fn collect_marker_texts(layout_box: &ceri_engine::LayoutDocument) -> Vec<String> {
        fn walk(b: &ceri_engine::LayoutDocument, out: &mut Vec<String>) {
            let mut stack = vec![&b.root];
            while let Some(cur) = stack.pop() {
                if cur.tag == "::marker" {
                    let s: String = cur.text.iter().map(|r| r.text.as_str()).collect();
                    out.push(s);
                }
                for child in cur.children.iter().rev() {
                    stack.push(child);
                }
            }
        }
        let mut out = Vec::new();
        walk(layout_box, &mut out);
        out
    }

    #[test]
    fn counter_style_systems_cyclic_numeric_alphabetic_symbolic_additive_fixed() {
        let css = r#"
            @counter-style cyc { system: cyclic; symbols: "A" "B"; suffix: ": "; }
            @counter-style num { system: numeric; symbols: "0" "1" "2"; suffix: "."; }
            @counter-style alp { system: alphabetic; symbols: "x" "y"; suffix: ") "; }
            @counter-style sym { system: symbolic; symbols: "*" "+"; suffix: " "; }
            @counter-style add { system: additive; additive-symbols: 5 "V", 4 "IV", 1 "I"; suffix: ". "; }
            @counter-style fix { system: fixed 2; symbols: "two" "three"; fallback: decimal; suffix: "! "; }
            .cyc { list-style-type: cyc; }
            .num { list-style-type: num; }
            .alp { list-style-type: alp; }
            .sym { list-style-type: sym; }
            .add { list-style-type: add; }
            .fix { list-style-type: fix; }
        "#;
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <ol class="cyc"><li>1</li><li>2</li><li>3</li></ol>
                <ol class="num"><li>1</li><li>2</li><li>3</li><li>4</li></ol>
                <ol class="alp"><li>1</li><li>2</li><li>3</li><li>4</li></ol>
                <ol class="sym"><li>1</li><li>2</li><li>3</li><li>4</li></ol>
                <ol class="add"><li value="1">1</li><li value="4">4</li><li value="6">6</li></ol>
                <ol class="fix"><li value="1">1</li><li value="2">2</li><li value="3">3</li><li value="4">4</li></ol>
            </body></html>"#,
        )
        .expect("doc");
        let sheet = Stylesheet::parse(css).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        let markers = collect_marker_texts(&laid);
        assert_eq!(
            markers,
            vec![
                // cyclic
                "A: ", "B: ", "A: ", // numeric base-3: 1, 2, 10, 11
                "1.", "2.", "10.", "11.", // alphabetic base-2: x, y, xx, xy
                "x) ", "y) ", "xx) ", "xy) ", // symbolic: *, +, **, ++
                "* ", "+ ", "** ", "++ ", // additive: I, IV, VI
                "I. ", "IV. ", "VI. ",
                // fixed starting at 2: 1 falls back to decimal ("1. "), 2->"two! ", 3->"three! ", 4->"4. "
                "1. ", "two! ", "three! ", "4. ",
            ]
        );
    }

    #[test]
    fn counter_style_extends_pad_negative_range_fallback_and_affixes() {
        let css = r#"
            @counter-style base-hex {
                system: numeric;
                symbols: "0" "1" "2" "3" "4" "5" "6" "7" "8" "9" "a" "b" "c" "d" "e" "f";
                prefix: "0x";
                suffix: " ";
            }
            @counter-style padded-hex {
                system: extends base-hex;
                pad: 3 "0";
                negative: "(" ")";
                range: -15 20;
                fallback: upper-roman;
            }
            @counter-style star-bullet {
                system: cyclic;
                symbols: "\2605";
                suffix: " ";
            }
            .hex { list-style-type: padded-hex; }
            .star { list-style-type: star-bullet; }
            .lit { list-style-type: "-> "; }
        "#;
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <ol class="hex">
                    <li value="-5">a</li>
                    <li value="10">b</li>
                    <li value="25">c</li>
                </ol>
                <ul class="star"><li>s</li></ul>
                <ul class="lit"><li>l</li></ul>
            </body></html>"#,
        )
        .expect("doc");
        let sheet = Stylesheet::parse(css).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        let markers = collect_marker_texts(&laid);
        assert_eq!(
            markers,
            vec![
                // -5 with negative "(" ")" (len 2) + "5" (len 1) = len 3 >= pad 3 -> "0x(5) "
                "0x(5) ",
                // 10 -> "a", padded to 3 -> "00a" -> "0x00a "
                "0x00a ",
                // 25 outside range -15..20 -> fallback upper-roman -> "XXV. "
                "XXV. ",
                // hex escape \2605 -> star
                "\u{2605} ",
                // literal string list-style-type
                "-> ",
            ]
        );
    }

    #[test]
    fn marker_pseudo_element_full_styling_and_content_override() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; padding-left: 60px; font-size: 16px; }
            ul { list-style-type: square; }
            #styled::marker {
                content: "ITEM ";
                color: #ff0000;
                font-size: 24px;
                font-weight: 700;
                text-transform: lowercase;
            }
            #hidden::marker { content: none; }
            #inside { list-style-position: inside; list-style-type: decimal; }
            #inside::marker { color: #0000ff; font-size: 20px; }
        </style></head><body>
            <ul>
                <li id="styled">first</li>
                <li id="hidden">second</li>
                <li id="inside">third</li>
            </ul>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        let doc = host.browser().document().expect("doc");
        let doc_ref = doc.borrow();
        let sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; padding-left: 60px; font-size: 16px; }
            ul { list-style-type: square; }
            #styled::marker {
                content: "ITEM ";
                color: #ff0000;
                font-size: 24px;
                font-weight: 700;
                text-transform: lowercase;
            }
            #hidden::marker { content: none; }
            #inside { list-style-position: inside; list-style-type: decimal; }
            #inside::marker { color: #0000ff; font-size: 20px; }
            "#,
        )
        .expect("sheet");
        let laid = layout(&doc_ref, &sheet, VIEWPORT);
        let styled_node = doc_ref.find_element_by_id("styled").expect("styled");
        let hidden_node = doc_ref.find_element_by_id("hidden").expect("hidden");

        // collect markers by owner node
        let mut styled_marker = None;
        let mut hidden_has_marker = false;
        let mut stack = vec![&laid.root];
        while let Some(b) = stack.pop() {
            if b.tag == "::marker" {
                if b.node == styled_node {
                    styled_marker = Some(b);
                }
                if b.node == hidden_node {
                    hidden_has_marker = true;
                }
            }
            for c in &b.children {
                stack.push(c);
            }
        }
        let m = styled_marker.expect("styled marker box");
        assert_eq!(m.text[0].text, "item ");
        assert_eq!(m.text[0].font_size, 24.0);
        assert_eq!(m.text[0].color.red, 255);
        assert_eq!(m.text[0].color.green, 0);
        assert!(!hidden_has_marker, "content: none must suppress ::marker");

        // verify red pixels actually rendered in the outside marker area (x < 60, y < 30)
        let has_red = (0..60).any(|x| {
            (0..30).any(|y| {
                let p = pixel_at(&canvas, x, y);
                p[0] > 180 && p[1] < 80 && p[2] < 80
            })
        });
        assert!(has_red, "styled red ::marker should paint pixels");
    }

    #[test]
    fn css_counters_reset_increment_set_nested_counters_and_marker() {
        let css = r#"
            @counter-style paren-alpha {
                system: extends upper-alpha;
                suffix: ") ";
            }
            .sec { counter-reset: s; }
            .item { counter-increment: s; }
            .item::before { content: counters(s, ".") ": "; }
            .jump { counter-set: s 10; counter-increment: s 2; }
            .jump::before { content: counter(s, lower-roman); }
            ol.custom li::marker { content: "[" counter(list-item, paren-alpha) "]"; }
        "#;
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div class="sec">
                    <div id="a" class="item">x
                        <div class="sec">
                            <div id="a1" class="item">x</div>
                            <div id="a2" class="item">x</div>
                        </div>
                    </div>
                    <div id="b" class="item">x</div>
                    <div id="c" class="jump"></div>
                </div>
                <ol class="custom"><li>one</li><li>two</li></ol>
            </body></html>"#,
        )
        .expect("doc");
        let sheet = Stylesheet::parse(css).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);

        let ids = ["a", "a1", "a2", "b", "c"];
        let mut by_node = std::collections::HashMap::new();
        let mut marker_texts = Vec::new();
        let mut stack = vec![&laid.root];
        while let Some(b) = stack.pop() {
            if b.tag == "::marker" {
                marker_texts.push(b.text.iter().map(|r| r.text.as_str()).collect::<String>());
            } else if !b.text.is_empty() && !b.tag.starts_with("::") {
                by_node
                    .entry(b.node)
                    .or_insert_with(String::new)
                    .push_str(&b.text.iter().map(|r| r.text.as_str()).collect::<String>());
            }
            for c in b.children.iter().rev() {
                stack.push(c);
            }
        }
        let before_texts: Vec<String> = ids
            .iter()
            .map(|id| {
                let n = doc.find_element_by_id(id).expect("item node");
                by_node.get(&n).cloned().unwrap_or_default()
            })
            .collect();
        // outer s=1, inner nested s=1..2 -> "1.1: x", "1.2: x", back to outer s=2, jump set 10 + inc 2 = 12 ("xii")
        assert_eq!(
            before_texts,
            vec!["1: x", "1.1: x", "1.2: x", "2: x", "xii"]
        );
        // counter() omits @counter-style prefix/suffix per css counter styles level 3
        assert_eq!(marker_texts, vec!["[A]", "[B]"]);
    }
}

mod svg_pattern_and_use {
    use super::*;

    #[test]
    fn svg_pattern_user_space_and_object_bounding_box_tiling() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="200" height="100" viewBox="0 0 200 100">
                <defs>
                    <pattern id="checker" patternUnits="userSpaceOnUse" width="20" height="20">
                        <rect x="0" y="0" width="20" height="20" fill="#ffffff"/>
                        <rect x="0" y="0" width="10" height="10" fill="#ff0000"/>
                        <rect x="10" y="10" width="10" height="10" fill="#0000ff"/>
                    </pattern>
                    <pattern id="obb" patternUnits="objectBoundingBox" patternContentUnits="objectBoundingBox" width="0.5" height="0.5">
                        <rect x="0" y="0" width="0.5" height="0.5" fill="#00ff00"/>
                        <rect x="0" y="0" width="0.25" height="0.25" fill="#ff00ff"/>
                    </pattern>
                </defs>
                <rect x="0" y="0" width="80" height="80" fill="url(#checker)"/>
                <rect x="100" y="0" width="80" height="80" fill="url(#obb)"/>
                <rect x="0" y="88" width="80" height="4" fill="none" stroke="url(#checker)" stroke-width="8"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // userSpaceOnUse 20x20 checker across (0..80, 0..80)
        assert_eq!(&pixel_at(&canvas, 5, 5)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 15, 5)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 15, 15)[..3], &[0, 0, 255]);
        // repeated tile at (40..60, 40..60)
        assert_eq!(&pixel_at(&canvas, 45, 45)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 55, 55)[..3], &[0, 0, 255]);
        // objectBoundingBox 0.5x0.5 on 80x80 at x=100 -> 40x40 tiles with 20x20 magenta top-left, green rest
        assert_eq!(&pixel_at(&canvas, 105, 5)[..3], &[255, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 125, 5)[..3], &[0, 255, 0]);
        assert_eq!(&pixel_at(&canvas, 145, 45)[..3], &[255, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 165, 45)[..3], &[0, 255, 0]);
        // stroke with url(#checker) at y=88 (mod 20 = 8 -> red in x=0..10, white in x=10..20)
        assert_eq!(&pixel_at(&canvas, 5, 88)[..3], &[255, 0, 0]);
    }

    #[test]
    fn svg_pattern_viewbox_transform_and_href_template_inheritance() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="200" height="100" viewBox="0 0 200 100">
                <defs>
                    <pattern id="base" patternUnits="userSpaceOnUse" width="20" height="20" viewBox="0 0 10 10">
                        <rect x="0" y="0" width="10" height="10" fill="#0000ff"/>
                        <rect x="0" y="0" width="5" height="10" fill="#ff0000"/>
                    </pattern>
                    <pattern id="derived" href="#base" patternTransform="rotate(90)"/>
                    <pattern id="selfref" patternUnits="userSpaceOnUse" width="20" height="20">
                        <rect x="0" y="0" width="20" height="20" fill="url(#selfref) #00ff00"/>
                    </pattern>
                </defs>
                <rect x="0" y="0" width="60" height="60" fill="url(#base)"/>
                <rect x="80" y="0" width="60" height="60" fill="url(#derived)"/>
                <rect x="150" y="0" width="40" height="40" fill="url(#selfref)"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // base: viewBox 0 0 10 10 mapped to 20x20 -> left half (0..10) red, right half (10..20) blue
        assert_eq!(&pixel_at(&canvas, 5, 10)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 15, 10)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 25, 10)[..3], &[255, 0, 0]);
        // derived inherits children & viewBox from #base and rotates 90 deg -> horizontal bands (top 0..10 red, bottom 10..20 blue)
        assert_eq!(&pixel_at(&canvas, 90, 5)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 90, 15)[..3], &[0, 0, 255]);
        // selfref terminates without recursing infinitely and uses fallback #00ff00 inside the tile
        assert_eq!(&pixel_at(&canvas, 160, 10)[..3], &[0, 255, 0]);
    }

    #[test]
    fn svg_use_symbol_viewbox_sizing_overflow_and_effects() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="200" height="100" viewBox="0 0 200 100">
                <defs>
                    <symbol id="badge" viewBox="0 0 20 10" overflow="hidden">
                        <rect x="0" y="0" width="20" height="10" fill="#ff0000"/>
                        <rect x="10" y="0" width="20" height="10" fill="#0000ff"/>
                    </symbol>
                    <symbol id="faded" viewBox="0 0 10 10" opacity="0.5">
                        <rect x="0" y="0" width="10" height="10" fill="#000000"/>
                    </symbol>
                </defs>
                <use id="u1" href="#badge" x="10" y="10" width="80" height="40"/>
                <use id="u2" href="#faded" x="120" y="10" width="40" height="40"/>
            </svg>
            <div id="out"></div>
            <script>
                const b = document.getElementById("u1").getBBox();
                document.getElementById("out").textContent = [b.x, b.y, b.width, b.height].map(Math.round).join(",");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // u1: badge 20x10 scaled 4x into (10,10,80,40): left half red, right half blue, clipped at x=90 by overflow:hidden
        assert_eq!(&pixel_at(&canvas, 30, 30)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 70, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 95, 30)[..3], &[255, 255, 255]);
        // u2: symbol opacity 0.5 black over white -> mid grey ~128
        let grey = pixel_at(&canvas, 140, 30);
        assert!(
            (120..=136).contains(&grey[0]),
            "expected ~128 grey, got {grey:?}"
        );
        // getBBox on <use> reports its expanded geometry
        assert_eq!(text_of(&mut host, "out"), "10,10,120,40");
    }

    #[test]
    fn svg_use_style_inheritance_currentcolor_nested_and_clip_path() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="200" height="100" viewBox="0 0 200 100">
                <defs>
                    <rect id="chip" x="0" y="0" width="20" height="20"/>
                    <rect id="cur" x="0" y="0" width="20" height="20" fill="currentColor"/>
                    <g id="pair">
                        <use href="#chip" x="0" y="0"/>
                        <use href="#chip" x="25" y="0"/>
                    </g>
                    <g id="loop"><use href="#loop" x="5" y="5"/></g>
                    <g id="clipgrp">
                        <rect x="120" y="10" width="30" height="30"/>
                    </g>
                    <clipPath id="cp">
                        <use href="#clipgrp"/>
                    </clipPath>
                </defs>
                <use href="#pair" x="10" y="10" fill="#ff0000"/>
                <use href="#cur" x="10" y="45" style="color: #00aa00"/>
                <use href="#loop" x="0" y="0"/>
                <rect x="100" y="0" width="80" height="80" fill="#0000ff" clip-path="url(#cp)"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // nested <use> inherits red fill from outer <use>
        assert_eq!(&pixel_at(&canvas, 20, 20)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 45, 20)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 32, 20)[..3], &[255, 255, 255]);
        // currentColor resolves from <use>'s color
        assert_eq!(&pixel_at(&canvas, 20, 55)[..3], &[0, 170, 0]);
        // clipPath with <use href="#clipgrp"> clips blue rect to (120..150, 10..40)
        assert_eq!(&pixel_at(&canvas, 135, 25)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 110, 25)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 160, 25)[..3], &[255, 255, 255]);
    }
}

// synthetic truetype builder for deterministic cross-platform typography and svg text wpts
mod synth_ttf {
    pub fn push_u16(buf: &mut Vec<u8>, v: u16) {
        buf.extend(v.to_be_bytes());
    }
    pub fn push_i16(buf: &mut Vec<u8>, v: i16) {
        buf.extend(v.to_be_bytes());
    }
    pub fn push_u32(buf: &mut Vec<u8>, v: u32) {
        buf.extend(v.to_be_bytes());
    }

    pub fn cov_f1(glyphs: &[u16]) -> Vec<u8> {
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_u16(&mut out, glyphs.len() as u16);
        for &g in glyphs {
            push_u16(&mut out, g);
        }
        out
    }

    pub fn anchor(x: i16, y: i16) -> Vec<u8> {
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_i16(&mut out, x);
        push_i16(&mut out, y);
        out
    }

    pub fn gdef_classes(classes: &[u16]) -> Vec<u8> {
        let mut out = Vec::new();
        push_u32(&mut out, 0x0001_0000);
        push_u16(&mut out, 12);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 1);
        push_u16(&mut out, 0);
        push_u16(&mut out, classes.len() as u16);
        for &c in classes {
            push_u16(&mut out, c);
        }
        out
    }

    pub fn ot_layout(
        script: [u8; 4],
        features: &[([u8; 4], Vec<u16>)],
        lookups: &[(u16, u16, Vec<Vec<u8>>)],
    ) -> Vec<u8> {
        let mut out = vec![0_u8; 10];
        out[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        let script_list_off = out.len() as u16;
        out[4..6].copy_from_slice(&script_list_off.to_be_bytes());
        push_u16(&mut out, 1);
        out.extend(script);
        push_u16(&mut out, 8);
        push_u16(&mut out, 4);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0xFFFF);
        push_u16(&mut out, features.len() as u16);
        for i in 0..features.len() {
            push_u16(&mut out, i as u16);
        }
        let feature_list_off = out.len() as u16;
        out[6..8].copy_from_slice(&feature_list_off.to_be_bytes());
        push_u16(&mut out, features.len() as u16);
        let mut feat_tables = Vec::new();
        let mut rel = 2 + features.len() * 6;
        for (tag, lidxs) in features {
            out.extend(tag);
            push_u16(&mut out, rel as u16);
            let mut ft = Vec::new();
            push_u16(&mut ft, 0);
            push_u16(&mut ft, lidxs.len() as u16);
            for &li in lidxs {
                push_u16(&mut ft, li);
            }
            rel += ft.len();
            feat_tables.push(ft);
        }
        for ft in feat_tables {
            out.extend(ft);
        }
        let lookup_list_off = out.len() as u16;
        out[8..10].copy_from_slice(&lookup_list_off.to_be_bytes());
        push_u16(&mut out, lookups.len() as u16);
        let mut ltables = Vec::new();
        let mut lrel = 2 + lookups.len() * 2;
        for (kind, flag, subs) in lookups {
            push_u16(&mut out, lrel as u16);
            let mut lt = Vec::new();
            push_u16(&mut lt, *kind);
            push_u16(&mut lt, *flag);
            push_u16(&mut lt, subs.len() as u16);
            let mut srel = 6 + subs.len() * 2;
            for sub in subs {
                push_u16(&mut lt, srel as u16);
                srel += sub.len();
            }
            for sub in subs {
                lt.extend(sub);
            }
            lrel += lt.len();
            ltables.push(lt);
        }
        for lt in ltables {
            out.extend(lt);
        }
        out
    }

    // builds a simple truetype contour for a filled rectangle [x0..x1, y0..y1] in font units
    fn rect_glyf(x0: i16, y0: i16, x1: i16, y1: i16) -> Vec<u8> {
        let mut g = Vec::new();
        push_i16(&mut g, 1); // numberofcontours = 1
        push_i16(&mut g, x0);
        push_i16(&mut g, y0);
        push_i16(&mut g, x1);
        push_i16(&mut g, y1);
        push_u16(&mut g, 3); // endptsofcontours[0] = 3 (4 points)
        push_u16(&mut g, 0); // instructionlength
        // 4 on-curve points using 16-bit deltas (flag = 0x01)
        g.extend([0x01_u8; 4]);
        // clockwise rectangle: (x0,y0) -> (x0,y1) -> (x1,y1) -> (x1,y0)
        let pts = [(x0, y0), (x0, y1), (x1, y1), (x1, y0)];
        let mut px = 0_i16;
        for &(x, _) in &pts {
            push_i16(&mut g, x - px);
            px = x;
        }
        let mut py = 0_i16;
        for &(_, y) in &pts {
            push_i16(&mut g, y - py);
            py = y;
        }
        while g.len() % 4 != 0 {
            g.push(0);
        }
        g
    }

    pub type GlyphSpec = (u16, Option<(i16, i16, i16, i16)>);

    pub fn build(
        cmap_pairs: &[(u16, u16)],
        glyphs: &[GlyphSpec],
        gdef: Option<Vec<u8>>,
        gsub: Option<Vec<u8>>,
        gpos: Option<Vec<u8>>,
    ) -> Vec<u8> {
        let num_glyphs = glyphs.len() as u16;
        let max_adv = glyphs.iter().map(|&(a, _)| a).max().unwrap_or(1000);
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (0_i16, 0_i16, 0_i16, 0_i16);
        for &(_, rect) in glyphs {
            if let Some((x0, y0, x1, y1)) = rect {
                min_x = min_x.min(x0);
                min_y = min_y.min(y0);
                max_x = max_x.max(x1);
                max_y = max_y.max(y1);
            }
        }
        let mut head = vec![0_u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        head[4..8].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5F0F_3CF5_u32.to_be_bytes());
        head[16..18].copy_from_slice(&0x0003_u16.to_be_bytes());
        head[18..20].copy_from_slice(&1000_u16.to_be_bytes());
        head[36..38].copy_from_slice(&min_x.to_be_bytes());
        head[38..40].copy_from_slice(&min_y.to_be_bytes());
        head[40..42].copy_from_slice(&max_x.to_be_bytes());
        head[42..44].copy_from_slice(&max_y.to_be_bytes());
        head[46..48].copy_from_slice(&8_u16.to_be_bytes());
        head[48..50].copy_from_slice(&2_i16.to_be_bytes());
        head[50..52].copy_from_slice(&1_i16.to_be_bytes());

        let mut hhea = vec![0_u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        hhea[4..6].copy_from_slice(&800_i16.to_be_bytes());
        hhea[6..8].copy_from_slice(&(-200_i16).to_be_bytes());
        hhea[10..12].copy_from_slice(&max_adv.to_be_bytes());
        hhea[16..18].copy_from_slice(&max_x.to_be_bytes());
        hhea[18..20].copy_from_slice(&1_i16.to_be_bytes());
        hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes());

        let mut maxp = vec![0_u8; 32];
        maxp[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
        maxp[6..8].copy_from_slice(&4_u16.to_be_bytes());
        maxp[8..10].copy_from_slice(&1_u16.to_be_bytes());

        let mut os2 = vec![0_u8; 96];
        os2[0..2].copy_from_slice(&4_u16.to_be_bytes());
        os2[2..4].copy_from_slice(&500_i16.to_be_bytes());
        os2[4..6].copy_from_slice(&400_u16.to_be_bytes());
        os2[6..8].copy_from_slice(&5_u16.to_be_bytes());
        os2[62..64].copy_from_slice(&0x00C0_u16.to_be_bytes());
        os2[64..66].copy_from_slice(&0x0020_u16.to_be_bytes());
        os2[66..68].copy_from_slice(&0xFFFF_u16.to_be_bytes());
        os2[68..70].copy_from_slice(&800_i16.to_be_bytes());
        os2[70..72].copy_from_slice(&(-200_i16).to_be_bytes());
        os2[74..76].copy_from_slice(&800_u16.to_be_bytes());
        os2[76..78].copy_from_slice(&200_u16.to_be_bytes());
        os2[86..88].copy_from_slice(&500_i16.to_be_bytes());
        os2[88..90].copy_from_slice(&700_i16.to_be_bytes());

        let mut post = vec![0_u8; 32];
        post[0..4].copy_from_slice(&0x0003_0000_u32.to_be_bytes());

        let mut name = Vec::new();
        let label: Vec<u8> = "WptFont"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        push_u16(&mut name, 0);
        push_u16(&mut name, 1);
        push_u16(&mut name, 18);
        push_u16(&mut name, 3);
        push_u16(&mut name, 1);
        push_u16(&mut name, 0x0409);
        push_u16(&mut name, 1);
        push_u16(&mut name, label.len() as u16);
        push_u16(&mut name, 0);
        name.extend(label);

        let mut hmtx = Vec::new();
        let mut glyf = Vec::new();
        let mut loca = Vec::new();
        for &(adv, rect) in glyphs {
            push_u16(&mut hmtx, adv);
            push_i16(&mut hmtx, rect.map_or(0, |r| r.0));
            push_u32(&mut loca, glyf.len() as u32);
            if let Some((x0, y0, x1, y1)) = rect {
                glyf.extend(rect_glyf(x0, y0, x1, y1));
            }
        }
        push_u32(&mut loca, glyf.len() as u32);
        if glyf.is_empty() {
            glyf.resize(4, 0);
        }

        let mut segs: Vec<(u16, u16)> = cmap_pairs.to_vec();
        segs.sort_by_key(|&(cp, _)| cp);
        let seg_count = (segs.len() + 1) as u16;
        let seg_count_x2 = seg_count * 2;
        let entry_selector = seg_count.ilog2() as u16;
        let search_range = 2 * (1_u16 << entry_selector);
        let range_shift = seg_count_x2 - search_range;
        let mut sub4 = Vec::new();
        push_u16(&mut sub4, 4);
        push_u16(&mut sub4, 14 + seg_count_x2 * 4 + 2);
        push_u16(&mut sub4, 0);
        push_u16(&mut sub4, seg_count_x2);
        push_u16(&mut sub4, search_range);
        push_u16(&mut sub4, entry_selector);
        push_u16(&mut sub4, range_shift);
        for &(cp, _) in &segs {
            push_u16(&mut sub4, cp);
        }
        push_u16(&mut sub4, 0xFFFF);
        push_u16(&mut sub4, 0);
        for &(cp, _) in &segs {
            push_u16(&mut sub4, cp);
        }
        push_u16(&mut sub4, 0xFFFF);
        for &(cp, gid) in &segs {
            push_i16(&mut sub4, gid.wrapping_sub(cp) as i16);
        }
        push_i16(&mut sub4, 1);
        for _ in 0..seg_count {
            push_u16(&mut sub4, 0);
        }
        let mut cmap = Vec::new();
        push_u16(&mut cmap, 0);
        push_u16(&mut cmap, 1);
        push_u16(&mut cmap, 3);
        push_u16(&mut cmap, 1);
        push_u32(&mut cmap, 12);
        cmap.extend(sub4);

        let mut tables = vec![
            (*b"OS/2", os2),
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
            (*b"name", name),
            (*b"post", post),
        ];
        if let Some(t) = gdef {
            tables.push((*b"GDEF", t));
        }
        if let Some(t) = gsub {
            tables.push((*b"GSUB", t));
        }
        if let Some(t) = gpos {
            tables.push((*b"GPOS", t));
        }
        tables.sort_by_key(|(tag, _)| *tag);
        let n = tables.len() as u16;
        let dir_es = n.ilog2() as u16;
        let dir_sr = 16 * (1_u16 << dir_es);
        let dir_rs = n * 16 - dir_sr;
        let mut out = Vec::new();
        push_u32(&mut out, 0x0001_0000);
        push_u16(&mut out, n);
        push_u16(&mut out, dir_sr);
        push_u16(&mut out, dir_es);
        push_u16(&mut out, dir_rs);
        let mut offset = 12 + usize::from(n) * 16;
        let mut records = Vec::new();
        let mut payloads = Vec::new();
        for (tag, mut data) in tables {
            let len = data.len() as u32;
            while data.len() % 4 != 0 {
                data.push(0);
            }
            records.push((tag, offset as u32, len));
            offset += data.len();
            payloads.push(data);
        }
        for (tag, off, len) in records {
            out.extend(tag);
            push_u32(&mut out, 0);
            push_u32(&mut out, off);
            push_u32(&mut out, len);
        }
        for p in payloads {
            out.extend(p);
        }
        out
    }
}

fn open_host_with_font(
    html: &str,
    font_path: &str,
    font_bytes: Vec<u8>,
    viewport: Size,
) -> EngineHost {
    let mut resources = bundle(html);
    resources
        .insert(font_path, "font/ttf", font_bytes)
        .expect("font resource");
    let mut host = EngineHost::new(Browser::new(resources), viewport);
    host.navigate("https://app.ceri.invalid/index.html")
        .expect("page should load");
    host
}

mod opentype_gpos_and_font_features {
    use super::*;
    use synth_ttf::{anchor, build, cov_f1, gdef_classes, ot_layout, push_i16, push_u16};

    #[test]
    fn gpos_mark_to_base_and_mark_to_mark_pixel_placement() {
        // 100px font: 1000 upm -> 100 upm = 10px
        // glyph 1 ('a'): adv 600, solid rect [100..500, 0..300] (x: 10..50, y above baseline: 0..30)
        // glyph 2 (u+0301): adv 0, solid rect [0..200, 0..150]; mark anchor (100, 0) -> base anchor (300, 450)
        //   => lands at x=[20..40], y_above_baseline=[45..60]
        // glyph 3 (u+0304): adv 0, solid rect [0..200, 0..100]; mark1 anchor (100, 0) -> mark2 anchor (100, 200)
        //   => lands at x=[20..40], y_above_baseline=[65..75]
        let gdef = gdef_classes(&[0, 1, 3, 3]);

        let mut mb = Vec::new();
        let mc = cov_f1(&[2]);
        let bc = cov_f1(&[1]);
        let mut ma = Vec::new();
        push_u16(&mut ma, 1);
        push_u16(&mut ma, 0);
        push_u16(&mut ma, 6);
        ma.extend(anchor(100, 0));
        let mut ba = Vec::new();
        push_u16(&mut ba, 1);
        push_u16(&mut ba, 4);
        ba.extend(anchor(300, 450));
        let o_mc = 12_u16;
        let o_bc = o_mc + mc.len() as u16;
        let o_ma = o_bc + bc.len() as u16;
        let o_ba = o_ma + ma.len() as u16;
        push_u16(&mut mb, 1);
        push_u16(&mut mb, o_mc);
        push_u16(&mut mb, o_bc);
        push_u16(&mut mb, 1);
        push_u16(&mut mb, o_ma);
        push_u16(&mut mb, o_ba);
        mb.extend(mc);
        mb.extend(bc);
        mb.extend(ma);
        mb.extend(ba);

        let mut mm = Vec::new();
        let m1c = cov_f1(&[3]);
        let m2c = cov_f1(&[2]);
        let mut m1a = Vec::new();
        push_u16(&mut m1a, 1);
        push_u16(&mut m1a, 0);
        push_u16(&mut m1a, 6);
        m1a.extend(anchor(100, 0));
        let mut m2a = Vec::new();
        push_u16(&mut m2a, 1);
        push_u16(&mut m2a, 4);
        m2a.extend(anchor(100, 200));
        let o1 = 12_u16;
        let o2 = o1 + m1c.len() as u16;
        let o3 = o2 + m2c.len() as u16;
        let o4 = o3 + m1a.len() as u16;
        push_u16(&mut mm, 1);
        push_u16(&mut mm, o1);
        push_u16(&mut mm, o2);
        push_u16(&mut mm, 1);
        push_u16(&mut mm, o3);
        push_u16(&mut mm, o4);
        mm.extend(m1c);
        mm.extend(m2c);
        mm.extend(m1a);
        mm.extend(m2a);

        let gpos = ot_layout(
            *b"latn",
            &[(*b"mark", vec![0]), (*b"mkmk", vec![1])],
            &[(4, 0, vec![mb]), (6, 0, vec![mm])],
        );
        let ttf = build(
            &[(b'a' as u16, 1), (0x0301, 2), (0x0304, 3)],
            &[
                (500, None),
                (600, Some((100, 0, 500, 300))),
                (0, Some((0, 0, 200, 150))),
                (0, Some((0, 0, 200, 100))),
            ],
            Some(gdef),
            None,
            Some(gpos),
        );

        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptMark"; src: url(/fonts/mark.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #t1, #t2 { font: 100px/100px "WptMark"; color: #000000; position: absolute; left: 20px; }
            #t1 { top: 20px; }
            #t2 { top: 140px; font-feature-settings: "mark" 0, "mkmk" 0; }
        </style></head><body>
            <div id="t1">a&#x0301;&#x0304;</div>
            <div id="t2">a&#x0301;&#x0304;</div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/mark.ttf", ttf, VIEWPORT);
        let canvas = render_frame(&mut host);
        // baseline of #t1 is at y = 20 + ascent(80) = 100
        // base 'a' occupies x=[30..70], y=[70..100]
        assert!(pixel_at(&canvas, 50, 85)[0] < 40, "base glyph should paint");
        // mark1 attached above center of 'a': x=[40..60], y=[40..55]
        assert!(
            pixel_at(&canvas, 50, 48)[0] < 40,
            "mark1 should attach above base"
        );
        // mark2 stacked above mark1: x=[40..60], y=[25..35]
        assert!(
            pixel_at(&canvas, 50, 30)[0] < 40,
            "mark2 should stack above mark1"
        );
        // unattached position to the right of 'a' (x=90, y=90) is empty when mark is on
        assert_eq!(&pixel_at(&canvas, 90, 90)[..3], &[255, 255, 255]);
        // #t2 has mark/mkmk off: baseline at y=220, mark lands at x=20+60..80..100, y=205..220
        assert!(
            pixel_at(&canvas, 90, 212)[0] < 40,
            "unattached mark paints after base"
        );
        assert_eq!(&pixel_at(&canvas, 50, 168)[..3], &[255, 255, 255]);
    }

    #[test]
    fn gpos_mark_to_ligature_component_attachment_pixels() {
        // 100px font: 'f'(1) + 'i'(2) -> ligature 'fi'(3, adv 1000, [0..1000, 0..200])
        // mark(4, adv 0, [0..200, 0..150]) attaches at comp 0 (anchor 200,450) and comp 1 (anchor 800,450)
        let gdef = gdef_classes(&[0, 1, 1, 2, 3]);

        let mut lig_sub = Vec::new();
        let lig_cov = cov_f1(&[1]);
        let mut lig_set = Vec::new();
        push_u16(&mut lig_set, 1);
        push_u16(&mut lig_set, 4);
        push_u16(&mut lig_set, 3);
        push_u16(&mut lig_set, 2);
        push_u16(&mut lig_set, 2);
        push_u16(&mut lig_sub, 1);
        push_u16(&mut lig_sub, 8);
        push_u16(&mut lig_sub, 1);
        push_u16(&mut lig_sub, 8 + lig_cov.len() as u16);
        lig_sub.extend(lig_cov);
        lig_sub.extend(lig_set);
        let gsub = ot_layout(
            *b"latn",
            &[(*b"liga", vec![0])],
            &[(4, 0x0008, vec![lig_sub])],
        );

        let mut ml = Vec::new();
        let mc = cov_f1(&[4]);
        let lc = cov_f1(&[3]);
        let mut ma = Vec::new();
        push_u16(&mut ma, 1);
        push_u16(&mut ma, 0);
        push_u16(&mut ma, 6);
        ma.extend(anchor(100, 0));
        let mut la = Vec::new();
        push_u16(&mut la, 1);
        push_u16(&mut la, 4);
        push_u16(&mut la, 2); // 2 components
        push_u16(&mut la, 6);
        push_u16(&mut la, 12);
        la.extend(anchor(200, 450));
        la.extend(anchor(800, 450));
        let o1 = 12_u16;
        let o2 = o1 + mc.len() as u16;
        let o3 = o2 + lc.len() as u16;
        let o4 = o3 + ma.len() as u16;
        push_u16(&mut ml, 1);
        push_u16(&mut ml, o1);
        push_u16(&mut ml, o2);
        push_u16(&mut ml, 1);
        push_u16(&mut ml, o3);
        push_u16(&mut ml, o4);
        ml.extend(mc);
        ml.extend(lc);
        ml.extend(ma);
        ml.extend(la);
        let gpos = ot_layout(*b"latn", &[(*b"mark", vec![0])], &[(5, 0, vec![ml])]);

        let ttf = build(
            &[(b'f' as u16, 1), (b'i' as u16, 2), (0x0301, 4)],
            &[
                (500, None),
                (500, Some((0, 0, 400, 200))),
                (500, Some((0, 0, 400, 200))),
                (1000, Some((0, 0, 1000, 200))),
                (0, Some((0, 0, 200, 150))),
            ],
            Some(gdef),
            Some(gsub),
            Some(gpos),
        );

        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptLig"; src: url(/fonts/lig.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #t { font: 100px/100px "WptLig"; color: #000000; position: absolute; left: 20px; top: 20px; }
        </style></head><body><div id="t">f&#x0301;i&#x0301;</div></body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/lig.ttf", ttf, VIEWPORT);
        let canvas = render_frame(&mut host);
        // baseline y=100; comp 0 mark lands at x=20+[10..30], y=[40..55]; comp 1 mark at x=20+[70..90], y=[40..55]
        assert!(
            pixel_at(&canvas, 40, 48)[0] < 40,
            "component 0 mark should attach"
        );
        assert!(
            pixel_at(&canvas, 100, 48)[0] < 40,
            "component 1 mark should attach"
        );
        // middle gap x=70, y=48 stays white
        assert_eq!(&pixel_at(&canvas, 70, 48)[..3], &[255, 255, 255]);
    }

    #[test]
    fn font_variant_numeric_tabular_nums_and_font_feature_settings() {
        // glyph 1 ('1', adv 300) -> gsub tnum replaces with glyph 3 (adv 600)
        // glyph 2 ('8', adv 600) -> gpos tnum singlepos on glyph 4 ('0', adv 400) adds +200 advance = 600
        let mut sub_tnum = Vec::new();
        let cov_one = cov_f1(&[1]);
        push_u16(&mut sub_tnum, 2); // singlesubst format 2
        push_u16(&mut sub_tnum, 8);
        push_u16(&mut sub_tnum, 1);
        push_u16(&mut sub_tnum, 3);
        sub_tnum.extend(cov_one);
        let gsub = ot_layout(*b"latn", &[(*b"tnum", vec![0])], &[(1, 0, vec![sub_tnum])]);

        let mut sp_tnum = Vec::new();
        let cov_zero = cov_f1(&[4]);
        push_u16(&mut sp_tnum, 1); // singlepos format 1
        push_u16(&mut sp_tnum, 8);
        push_u16(&mut sp_tnum, 0x0004); // xadvance
        push_i16(&mut sp_tnum, 200);
        sp_tnum.extend(cov_zero);
        let gpos = ot_layout(*b"latn", &[(*b"tnum", vec![0])], &[(1, 0, vec![sp_tnum])]);

        let ttf = build(
            &[(b'1' as u16, 1), (b'8' as u16, 2), (b'0' as u16, 4)],
            &[
                (500, None),
                (300, Some((50, 0, 250, 500))),
                (600, Some((50, 0, 550, 500))),
                (600, Some((150, 0, 450, 500))),
                (400, Some((50, 0, 350, 500))),
            ],
            None,
            Some(gsub),
            Some(gpos),
        );

        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptNum"; src: url(/fonts/num.ttf); }
            * { margin: 0; padding: 0; }
            span { font: 100px/100px "WptNum"; display: inline-block; }
            #tnum { font-variant-numeric: tabular-nums; }
            #shorthand { font-variant: tabular-nums; }
            #override { font-variant-numeric: tabular-nums; font-feature-settings: "tnum" 0; }
            #sup { width: 10px; }
            @supports (font-variant: tabular-nums) and (font-variant-numeric: tabular-nums) and (font-feature-settings: "tnum" 1) {
                #sup { width: 99px; }
            }
        </style></head><body>
            <span id="prop1">11</span>
            <span id="prop8">88</span>
            <span id="tnum">10</span>
            <span id="shorthand">10</span>
            <span id="override">10</span>
            <div id="sup"></div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("prop1"), w("prop8"), w("tnum"), w("shorthand"), w("override"), w("sup")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/num.ttf", ttf, VIEWPORT);
        let _ = render_frame(&mut host);
        // prop1: 30+30=60; prop8: 60+60=120; tnum("10"): gsub 60 + gpos 60 = 120; shorthand: 120; override: 30+40=70
        assert_eq!(text_of(&mut host, "out"), "60,120,120,120,70,99");
    }

    #[test]
    fn gpos_rtl_mark_positioning_and_pair_pos_y_placement() {
        // arabic base beh (u+0628 -> gid 1, adv 600, [100..500, 0..250])
        // + fatha (u+064e -> gid 2, adv 0, [0..200, 0..100]) with marktobase anchor (300,450) <-> (100,0)
        // + pairpos on 'a'(3) + 'v'(4) raising 'v' by yplacement +300
        let gdef = gdef_classes(&[0, 1, 3, 1, 1]);

        let mut mb = Vec::new();
        let mc = cov_f1(&[2]);
        let bc = cov_f1(&[1]);
        let mut ma = Vec::new();
        push_u16(&mut ma, 1);
        push_u16(&mut ma, 0);
        push_u16(&mut ma, 6);
        ma.extend(anchor(100, 0));
        let mut ba = Vec::new();
        push_u16(&mut ba, 1);
        push_u16(&mut ba, 4);
        ba.extend(anchor(300, 450));
        let o1 = 12_u16;
        let o2 = o1 + mc.len() as u16;
        let o3 = o2 + bc.len() as u16;
        let o4 = o3 + ma.len() as u16;
        push_u16(&mut mb, 1);
        push_u16(&mut mb, o1);
        push_u16(&mut mb, o2);
        push_u16(&mut mb, 1);
        push_u16(&mut mb, o3);
        push_u16(&mut mb, o4);
        mb.extend(mc);
        mb.extend(bc);
        mb.extend(ma);
        mb.extend(ba);

        // pairpos format 1: glyph 3 + glyph 4 -> value2 yplacement = +300
        let mut pp = Vec::new();
        let pp_cov = cov_f1(&[3]);
        let mut pset = Vec::new();
        push_u16(&mut pset, 1);
        push_u16(&mut pset, 4); // secondglyph = 4
        push_i16(&mut pset, 300); // value2.yplacement = +300
        push_u16(&mut pp, 1);
        push_u16(&mut pp, 12);
        push_u16(&mut pp, 0x0000); // valueformat1 = 0
        push_u16(&mut pp, 0x0002); // valueformat2 = yplacement
        push_u16(&mut pp, 1);
        push_u16(&mut pp, 12 + pp_cov.len() as u16);
        pp.extend(pp_cov);
        pp.extend(pset);

        let gpos = ot_layout(
            *b"DFLT",
            &[(*b"mark", vec![0]), (*b"kern", vec![1])],
            &[(4, 0, vec![mb]), (2, 0, vec![pp])],
        );
        let ttf = build(
            &[(0x0628, 1), (0x064E, 2), (b'A' as u16, 3), (b'V' as u16, 4)],
            &[
                (500, None),
                (600, Some((100, 0, 500, 250))),
                (0, Some((0, 0, 200, 100))),
                (500, Some((0, 0, 300, 200))),
                (500, Some((0, 0, 300, 200))),
            ],
            Some(gdef),
            None,
            Some(gpos),
        );

        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptRtl"; src: url(/fonts/rtl.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #rtl { font: 100px/100px "WptRtl"; color: #000000; direction: rtl; width: 200px; position: absolute; left: 0; top: 20px; }
            #pair { font: 100px/100px "WptRtl"; color: #000000; position: absolute; left: 20px; top: 140px; }
        </style></head><body>
            <div id="rtl">&#x0628;&#x064E;</div>
            <div id="pair">AV</div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/rtl.ttf", ttf, VIEWPORT);
        let canvas = render_frame(&mut host);
        // rtl run aligns to right edge (x=200): base spans x=[140..200], glyph body [150..190], baseline y=100
        assert!(pixel_at(&canvas, 170, 88)[0] < 40, "rtl base should paint");
        // mark centers over base at x=[160..180], y=[45..55]
        assert!(
            pixel_at(&canvas, 170, 50)[0] < 40,
            "rtl mark should attach above base"
        );
        // #pair: baseline y=220; 'a' at x=[20..50], y=[200..220]; 'v' raised +30px to x=[70..100], y=[170..190]
        assert!(
            pixel_at(&canvas, 35, 210)[0] < 40,
            "first glyph paints on baseline"
        );
        assert!(
            pixel_at(&canvas, 85, 180)[0] < 40,
            "second glyph raised by PairPos YPlacement"
        );
        assert_eq!(&pixel_at(&canvas, 85, 210)[..3], &[255, 255, 255]);
    }
}

mod css_text_shadow_lists {
    use super::*;
    use synth_ttf::build;

    fn block_font() -> Vec<u8> {
        build(
            &[(b'X' as u16, 1)],
            &[(500, None), (400, Some((0, 0, 400, 400)))],
            None,
            None,
            None,
        )
    }

    #[test]
    fn text_shadow_multi_layer_paint_order_and_currentcolor() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBlk"; src: url(/fonts/blk.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #multi {
                font: 50px/50px "WptBlk";
                color: #000000;
                position: absolute; left: 10px; top: 10px;
                text-shadow: 30px 0 0 #ff0000, 30px 0 0 #0000ff, 60px 0 0 #00aa00;
            }
            #parent {
                font: 50px/50px "WptBlk";
                color: #ff0000;
                position: absolute; left: 10px; top: 90px;
                text-shadow: 30px 0 0;
            }
            #child { color: #0000ff; }
        </style></head><body>
            <div id="multi">X</div>
            <div id="parent"><span id="child">X</span></div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/blk.ttf", block_font(), VIEWPORT);
        let canvas = render_frame(&mut host);
        // 'x' glyph is 20x20px at baseline y=10+40=50 -> y=[30..50], x=[10..30]
        assert_eq!(&pixel_at(&canvas, 20, 40)[..3], &[0, 0, 0]);
        // at +30px (x=50, y=40): first shadow (#ff0000) paints on top of second shadow (#0000ff)
        assert_eq!(&pixel_at(&canvas, 50, 40)[..3], &[255, 0, 0]);
        // at +60px (x=80, y=40): third shadow (#00aa00) paints cleanly
        assert_eq!(&pixel_at(&canvas, 80, 40)[..3], &[0, 170, 0]);
        // inherited omitted shadow color resolves against #child's currentcolor (#0000ff), y=[110..130]
        assert_eq!(&pixel_at(&canvas, 50, 120)[..3], &[0, 0, 255]);
    }

    #[test]
    fn text_shadow_blurred_list_ink_bounds_and_validation() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBlk"; src: url(/fonts/blk.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #t {
                font: 50px/50px "WptBlk";
                color: #000000;
                position: absolute; left: 20px; top: 20px;
                text-shadow: 40px 0 0 #ff0000, 90px 0 6px #0000ff;
                text-shadow: inset 10px 10px #00ff00;
                text-shadow: 10px 10px -4px #00ff00;
                text-shadow: 10px #00ff00 10px;
            }
            #sup_ok, #sup_bad { width: 10px; height: 10px; }
            @supports (text-shadow: 1px 2px 3px red, -1px 0 blue) { #sup_ok { width: 88px; } }
            @supports (text-shadow: inset 1px 1px red) { #sup_bad { width: 88px; } }
        </style></head><body>
            <div id="t">X</div>
            <div id="sup_ok"></div>
            <div id="sup_bad"></div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = w("sup_ok") + "," + w("sup_bad");
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/blk.ttf", block_font(), VIEWPORT);
        let canvas = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "88,10");
        // invalid declarations were dropped so both valid shadows paint
        assert_eq!(&pixel_at(&canvas, 70, 50)[..3], &[255, 0, 0]);
        let blurred = pixel_at(&canvas, 120, 50);
        assert!(
            blurred[2] > blurred[0] + 40,
            "second blurred blue shadow should paint at +90px, got {blurred:?}"
        );
    }

    #[test]
    fn text_shadow_multi_item_transition_and_vertical_writing_mode() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBlk"; src: url(/fonts/blk.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #anim {
                font: 50px/50px "WptBlk";
                color: #000000;
                position: absolute; left: 10px; top: 10px;
                text-shadow: 20px 0 0 #ff0000, 40px 0 0 #0000ff;
                transition: text-shadow 1000ms linear;
            }
            #anim.on {
                text-shadow: 60px 0 0 #ff0000, 100px 0 0 #0000ff;
            }
            #vert {
                font: 50px/50px "WptBlk";
                color: #000000;
                writing-mode: vertical-rl;
                position: absolute; left: 220px; top: 20px;
                text-shadow: 0 30px 0 #ff0000, 0 60px 0 #00aa00;
            }
        </style></head><body>
            <div id="anim">X</div>
            <div id="vert">X</div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/blk.ttf", block_font(), VIEWPORT);
        let _ = render_frame(&mut host);
        set_attr(&mut host, "anim", "class", "on");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        let _ = render_frame(&mut host);
        host.input(InputEvent::AdvanceTime(500)).unwrap();
        let canvas = render_frame(&mut host);
        // at t=0.5: shadow 0 is at +40px (x=60), shadow 1 is at +70px (x=90)
        assert_eq!(&pixel_at(&canvas, 60, 40)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 90, 40)[..3], &[0, 0, 255]);
        // vertical-rl sideways text carries multi-shadow pixels cleanly
        let mut saw_red = false;
        let mut saw_green = false;
        for y in 20..160 {
            for x in 200..310 {
                let p = pixel_at(&canvas, x, y);
                if p[0] > 200 && p[1] < 40 && p[2] < 40 {
                    saw_red = true;
                }
                if p[1] > 140 && p[0] < 40 && p[2] < 40 {
                    saw_green = true;
                }
            }
        }
        assert!(
            saw_red && saw_green,
            "vertical text should render both shadows"
        );
    }
}

mod css_clip_path_basic_shapes {
    use super::*;

    #[test]
    fn clip_path_inset_circle_ellipse_pixels_and_hit_testing() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; height: 300px; }
            .box { width: 100px; height: 100px; position: absolute; top: 10px; }
            #ins { left: 10px; background: #ff0000; clip-path: inset(15px 20px round 10px); }
            #cir { left: 130px; background: #00aa00; clip-path: circle(35px at 50% 50%); }
            #ell { left: 250px; background: #0000ff; clip-path: ellipse(45px 20px at 50% 50%); }
        </style></head><body>
            <div id="ins" class="box"></div>
            <div id="cir" class="box"></div>
            <div id="ell" class="box"></div>
            <div id="out"></div>
            <script>
                const hit = (x, y) => {
                    const el = document.elementFromPoint(x, y);
                    return el ? (el.id || el.tagName) : "none";
                };
                document.getElementById("out").textContent = [
                    hit(60, 60), hit(15, 15),
                    hit(180, 60), hit(135, 15),
                    hit(300, 60), hit(300, 20)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // inset(15px 20px round 10px): center painted red, outer margin clipped white
        assert_eq!(&pixel_at(&canvas, 60, 60)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 15, 15)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 31, 26)[..3], &[255, 255, 255]); // rounded corner cut
        // circle(35px): center green, corner outside circle white
        assert_eq!(&pixel_at(&canvas, 180, 60)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 135, 15)[..3], &[255, 255, 255]);
        // ellipse(45px 20px): horizontal edge inside blue, vertical edge outside white
        assert_eq!(&pixel_at(&canvas, 335, 60)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 300, 20)[..3], &[255, 255, 255]);
        // hit-testing matches clip regions
        assert_eq!(text_of(&mut host, "out"), "ins,BODY,cir,BODY,ell,BODY");
    }

    #[test]
    fn clip_path_polygon_nonzero_and_evenodd_fill_rules() {
        // concentric outer square + inner square wound same direction: nonzero fills center, evenodd punches hole
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; height: 300px; }
            .box { width: 100px; height: 100px; position: absolute; top: 10px; }
            #nz {
                left: 10px; background: #ff0000;
                clip-path: polygon(nonzero, 0% 0%, 100% 0%, 100% 100%, 0% 100%, 0% 0%, 25% 25%, 75% 25%, 75% 75%, 25% 75%, 25% 25%);
            }
            #eo {
                left: 130px; background: #0000ff;
                clip-path: polygon(evenodd, 0% 0%, 100% 0%, 100% 100%, 0% 100%, 0% 0%, 25% 25%, 75% 25%, 75% 75%, 25% 75%, 25% 25%);
            }
        </style></head><body>
            <div id="nz" class="box"></div>
            <div id="eo" class="box"></div>
            <div id="out"></div>
            <script>
                const hit = (x, y) => document.elementFromPoint(x, y)?.id || "BODY";
                document.getElementById("out").textContent = [
                    hit(60, 60), hit(140, 40), hit(180, 60)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        assert_eq!(&pixel_at(&canvas, 60, 60)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 140, 40)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 180, 60)[..3], &[255, 255, 255]);
        assert_eq!(text_of(&mut host, "out"), "nz,eo,BODY");
    }

    #[test]
    fn clip_path_reference_boxes_xywh_rect_and_path() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #padbox {
                position: absolute; left: 10px; top: 10px;
                width: 80px; height: 80px;
                border: 15px solid #ff0000;
                background: #00aa00;
                clip-path: padding-box;
            }
            #xy {
                position: absolute; left: 110px; top: 10px;
                width: 80px; height: 80px; background: #0000ff;
                clip-path: xywh(10px 10px 40px 30px);
            }
            #rc {
                position: absolute; left: 210px; top: 10px;
                width: 80px; height: 80px; background: #aa00aa;
                clip-path: rect(15px 65px 65px 15px);
            }
            #pth {
                position: absolute; left: 10px; top: 110px;
                width: 80px; height: 80px; background: #ff8800;
                clip-path: path("M 0 0 L 80 0 L 0 80 Z");
            }
        </style></head><body>
            <div id="padbox"></div>
            <div id="xy"></div>
            <div id="rc"></div>
            <div id="pth"></div>
            <div id="out"></div>
            <script>
                const hit = (x, y) => document.elementFromPoint(x, y)?.id || "BODY";
                document.getElementById("out").textContent = [
                    hit(15, 50), hit(50, 50),
                    hit(130, 30), hit(170, 60),
                    hit(250, 50), hit(215, 50),
                    hit(20, 120), hit(75, 175)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // padding-box clips away the 15px red border, keeping the inner green padding box
        assert_eq!(&pixel_at(&canvas, 15, 50)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 50, 50)[..3], &[0, 170, 0]);
        // xywh(10, 10, 40, 30) -> (120..160, 20..50)
        assert_eq!(&pixel_at(&canvas, 130, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 170, 60)[..3], &[255, 255, 255]);
        // rect(15, 65, 65, 15) -> (225..275, 25..75)
        assert_eq!(&pixel_at(&canvas, 250, 50)[..3], &[170, 0, 170]);
        assert_eq!(&pixel_at(&canvas, 215, 50)[..3], &[255, 255, 255]);
        // path upper-left triangle: (20,120) inside orange, (75,175) outside white
        assert_eq!(&pixel_at(&canvas, 20, 120)[..3], &[255, 136, 0]);
        assert_eq!(&pixel_at(&canvas, 75, 175)[..3], &[255, 255, 255]);
        assert_eq!(
            text_of(&mut host, "out"),
            "BODY,padbox,xy,BODY,rc,BODY,pth,BODY"
        );
    }

    #[test]
    fn clip_path_supports_and_transitions() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #box {
                position: absolute; left: 10px; top: 10px;
                width: 100px; height: 100px; background: #ff0000;
                clip-path: inset(0px);
                transition: clip-path 1000ms linear;
            }
            #box.shrunk { clip-path: inset(40px); }
            #cir {
                position: absolute; left: 130px; top: 10px;
                width: 100px; height: 100px; background: #0000ff;
                clip-path: circle(10px at 50% 50%);
                transition: clip-path 1000ms linear;
            }
            #cir.big { clip-path: circle(50px at 50% 50%); }
            #s1, #s2, #s3 { width: 10px; height: 10px; }
            @supports (clip-path: inset(5px round 4px)) and (clip-path: polygon(0 0, 100% 0, 50% 100%)) {
                #s1 { width: 77px; }
            }
            @supports (clip-path: padding-box circle(20px)) and (clip-path: path("M0 0 L10 0 L10 10 Z")) {
                #s2 { width: 77px; }
            }
            @supports (clip-path: circle(-5px)) {
                #s3 { width: 77px; }
            }
        </style></head><body>
            <div id="box"></div>
            <div id="cir"></div>
            <div id="s1"></div>
            <div id="s2"></div>
            <div id="s3"></div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [w("s1"), w("s2"), w("s3")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "77,77,10");
        set_attr(&mut host, "box", "class", "shrunk");
        set_attr(&mut host, "cir", "class", "big");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        let _ = render_frame(&mut host);
        host.input(InputEvent::AdvanceTime(500)).unwrap();
        let canvas = render_frame(&mut host);
        // at t=0.5: inset(20px) -> visible inside [30..90], clipped at x=20
        assert_eq!(&pixel_at(&canvas, 20, 60)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 35, 60)[..3], &[255, 0, 0]);
        // at t=0.5: circle(30px) centered at (180,60) -> (205,60) inside blue, (218,60) outside white
        assert_eq!(&pixel_at(&canvas, 205, 60)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 218, 60)[..3], &[255, 255, 255]);
    }
}

mod svg_text_tspan_and_markers {
    use super::*;
    use synth_ttf::{anchor, build, cov_f1, gdef_classes, ot_layout, push_u16};

    #[test]
    fn svg_text_tspan_chunks_anchor_styles_and_offsets() {
        // 50px font: 'a'/'b'/'c' are 400 upm wide (20px) with solid 400x400 glyph box
        let ttf = build(
            &[(b'A' as u16, 1), (b'B' as u16, 2), (b'C' as u16, 3)],
            &[
                (500, None),
                (400, Some((0, 0, 400, 400))),
                (400, Some((0, 0, 400, 400))),
                (400, Some((0, 0, 400, 400))),
            ],
            None,
            None,
            None,
        );
        let html = r##"<!doctype html><html><head><style>
            @font-face { font-family: "WptSvg"; src: url(/fonts/svg.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
            text { font-family: "WptSvg"; font-size: 50px; }
        </style></head><body>
            <svg width="240" height="120" viewBox="0 0 240 120">
                <text x="100" y="40" text-anchor="middle">
                    <tspan fill="#ff0000">A</tspan><tspan fill="#0000ff" dx="10">B</tspan><tspan x="20" y="95" text-anchor="start" fill="#00aa00">C</tspan>
                </text>
            </svg>
        </body></html>"##;

        let mut host = open_host_with_font(html, "/fonts/svg.ttf", ttf, VIEWPORT);
        let canvas = render_frame(&mut host);
        // chunk 0: 'a' (20px) + dx(10px) + 'b' (20px) = 50px centered at x=100 -> x=[75..125], y=[20..40]
        // 'a' red at x=[75..95], gap at x=[95..105], 'b' blue at x=[105..125]
        assert_eq!(&pixel_at(&canvas, 85, 30)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 100, 30)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 115, 30)[..3], &[0, 0, 255]);
        // chunk 1: explicit x=20, y=95, text-anchor="start" -> 'c' green at x=[20..40], y=[75..95]
        assert_eq!(&pixel_at(&canvas, 30, 85)[..3], &[0, 170, 0]);
    }

    #[test]
    fn svg_text_dominant_baseline_and_gpos_marks() {
        let gdef = gdef_classes(&[0, 1, 3]);
        let mut mb = Vec::new();
        let mc = cov_f1(&[2]);
        let bc = cov_f1(&[1]);
        let mut ma = Vec::new();
        push_u16(&mut ma, 1);
        push_u16(&mut ma, 0);
        push_u16(&mut ma, 6);
        ma.extend(anchor(100, 0));
        let mut ba = Vec::new();
        push_u16(&mut ba, 1);
        push_u16(&mut ba, 4);
        ba.extend(anchor(300, 500));
        let o1 = 12_u16;
        let o2 = o1 + mc.len() as u16;
        let o3 = o2 + bc.len() as u16;
        let o4 = o3 + ma.len() as u16;
        push_u16(&mut mb, 1);
        push_u16(&mut mb, o1);
        push_u16(&mut mb, o2);
        push_u16(&mut mb, 1);
        push_u16(&mut mb, o3);
        push_u16(&mut mb, o4);
        mb.extend(mc);
        mb.extend(bc);
        mb.extend(ma);
        mb.extend(ba);
        let gpos = ot_layout(*b"latn", &[(*b"mark", vec![0])], &[(4, 0, vec![mb])]);
        let ttf = build(
            &[(b'a' as u16, 1), (0x0301, 2)],
            &[
                (500, None),
                (600, Some((100, 0, 500, 300))),
                (0, Some((0, 0, 200, 150))),
            ],
            Some(gdef),
            None,
            Some(gpos),
        );

        let html = r##"<!doctype html><html><head><style>
            @font-face { font-family: "WptSvgMark"; src: url(/fonts/smark.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
            text { font-family: "WptSvgMark"; font-size: 100px; fill: #000000; }
        </style></head><body>
            <svg width="240" height="160" viewBox="0 0 240 160">
                <text x="10" y="90">a&#x0301;</text>
                <text x="120" y="30" dominant-baseline="hanging">a</text>
            </svg>
        </body></html>"##;

        let mut host = open_host_with_font(html, "/fonts/smark.ttf", ttf, VIEWPORT);
        let canvas = render_frame(&mut host);
        // first <text>: baseline y=90, base 'a' x=[20..60], y=[60..90]; mark centered above at x=[30..50], y=[25..40]
        assert!(pixel_at(&canvas, 40, 75)[0] < 40, "svg base paints");
        assert!(
            pixel_at(&canvas, 40, 32)[0] < 40,
            "svg gpos mark paints above base"
        );
        // second <text>: dominant-baseline="hanging" shifts baseline down from y=30 by 0.8*ascent(80)=64 -> y=94
        assert!(
            pixel_at(&canvas, 150, 80)[0] < 40,
            "hanging baseline shifts glyph downward"
        );
        assert_eq!(&pixel_at(&canvas, 150, 20)[..3], &[255, 255, 255]);
    }

    #[test]
    fn svg_markers_start_mid_end_auto_orient_and_reverse() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="240" height="140" viewBox="0 0 240 140">
                <defs>
                    <marker id="arrow" viewBox="0 0 10 10" refX="0" refY="5" markerWidth="16" markerHeight="16" markerUnits="userSpaceOnUse" orient="auto-start-reverse">
                        <rect x="0" y="0" width="10" height="10" fill="#ff0000"/>
                    </marker>
                    <marker id="dot" viewBox="0 0 10 10" refX="5" refY="5" markerWidth="14" markerHeight="14" markerUnits="userSpaceOnUse">
                        <rect x="0" y="0" width="10" height="10" fill="#00aa00"/>
                    </marker>
                    <marker id="endbox" viewBox="0 0 10 10" refX="0" refY="5" markerWidth="16" markerHeight="16" markerUnits="userSpaceOnUse" orient="auto">
                        <rect x="0" y="0" width="10" height="10" fill="#0000ff"/>
                    </marker>
                    <marker id="loop" markerWidth="10" markerHeight="10">
                        <path d="M0 0 L5 5" marker-end="url(#loop)"/>
                    </marker>
                </defs>
                <polyline points="40,40 120,40 120,100" fill="none" stroke="#000000" stroke-width="2"
                    marker-start="url(#arrow)" marker-mid="url(#dot)" marker-end="url(#endbox)"/>
                <path d="M 180 20 L 200 20" stroke="#000000" marker-end="url(#loop)"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // start vertex (40,40) has orient="auto-start-reverse" on rightward segment -> rotated 180deg, red extends left to x=[24..40]
        assert_eq!(&pixel_at(&canvas, 32, 40)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 48, 35)[..3], &[255, 255, 255]);
        // mid vertex (120,40) has green centered dot at (113..127, 33..47)
        assert_eq!(&pixel_at(&canvas, 120, 35)[..3], &[0, 170, 0]);
        // end vertex (120,100) has orient="auto" on downward segment (+90deg) -> blue extends down to y=[100..116]
        assert_eq!(&pixel_at(&canvas, 120, 108)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 120, 92)[..3], &[0, 0, 0]); // stroke line only, not blue
    }
}

mod bidi_uax9_paragraphs {
    use super::*;
    use synth_ttf::build;

    // uniform 500-upm block glyphs so visual order can be verified directly by span color
    fn bidi_block_font() -> Vec<u8> {
        let cps: &[u16] = &[
            b' ' as u16,
            b'-' as u16,
            b'1' as u16,
            b'2' as u16,
            b'3' as u16,
            b'A' as u16,
            b'B' as u16,
            0x05D0, // hebrew alef
            0x05D1, // hebrew bet
        ];
        let mut cmap = Vec::with_capacity(cps.len());
        let mut glyphs = vec![(500, None)];
        for (idx, &cp) in cps.iter().enumerate() {
            let gid = (idx + 1) as u16;
            cmap.push((cp, gid));
            let rect = if cp == b' ' as u16 {
                None
            } else {
                Some((50, 0, 450, 400))
            };
            glyphs.push((500, rect));
        }
        build(&cmap, &glyphs, None, None, None)
    }

    #[test]
    fn bidi_paragraph_cross_inline_boundaries_and_numbers() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBidi"; src: url(/fonts/bidi.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            .row { font: 50px/50px "WptBidi"; width: 200px; position: absolute; left: 0; }
            #rtl_para { top: 0; direction: rtl; }
            #ltr_para { top: 60px; direction: ltr; }
        </style></head><body>
            <div id="rtl_para" class="row"><span style="color:#ff0000">&#x05D0;</span><span style="color:#0000ff">&#x05D1;</span><span style="color:#00aa00">A</span><span style="color:#aa00aa">B</span></div>
            <div id="ltr_para" class="row"><span style="color:#ff0000">&#x05D0;</span><span style="color:#00aa00">1</span><span style="color:#0000ff">&#x05D1;</span></div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/bidi.ttf", bidi_block_font(), VIEWPORT);
        let canvas = render_frame(&mut host);

        // rtl paragraph (25px per glyph, right-aligned at x=[100..200], glyph body y=[20..40]):
        // logical [alef(l1), bet(l1), a(l2), b(l2)] -> visual l->r: a(green), b(purple), bet(blue), alef(red)
        assert_eq!(&pixel_at(&canvas, 112, 30)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 137, 30)[..3], &[170, 0, 170]);
        assert_eq!(&pixel_at(&canvas, 162, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 187, 30)[..3], &[255, 0, 0]);

        // ltr paragraph with rtl spans split across a digit (x=[0..75], y=[80..100]):
        // levels [alef(1), 1(2), bet(1)] -> visual l->r: bet(blue), 1(green), alef(red)
        assert_eq!(&pixel_at(&canvas, 12, 90)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 37, 90)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 62, 90)[..3], &[255, 0, 0]);
    }

    #[test]
    fn bidi_unicode_bidi_embed_override_and_isolate_override() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBidi"; src: url(/fonts/bidi.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            .row { font: 50px/50px "WptBidi"; width: 200px; position: absolute; left: 0; }
            #ov { top: 0; }
            #bdo_row { top: 60px; }
            #emb_on { top: 120px; }
            #emb_off { top: 180px; }
        </style></head><body>
            <div id="ov" class="row"><span style="unicode-bidi: bidi-override; direction: rtl"><span style="color:#ff0000">A</span><span style="color:#0000ff">B</span></span></div>
            <div id="bdo_row" class="row"><bdo dir="rtl"><span style="color:#ff0000">A</span><span style="color:#0000ff">B</span></bdo></div>
            <div id="emb_on" class="row"><span style="unicode-bidi: embed; direction: rtl"><span style="color:#00aa00">&#x05D0;</span><span style="color:#ff0000">A</span></span></div>
            <div id="emb_off" class="row"><span style="unicode-bidi: normal; direction: rtl"><span style="color:#00aa00">&#x05D0;</span><span style="color:#ff0000">A</span></span></div>
            <div id="out"></div>
            <script>
                document.getElementById("out").textContent = [
                    CSS.supports("unicode-bidi", "normal"),
                    CSS.supports("unicode-bidi", "embed"),
                    CSS.supports("unicode-bidi", "isolate"),
                    CSS.supports("unicode-bidi", "bidi-override"),
                    CSS.supports("unicode-bidi", "isolate-override"),
                    CSS.supports("unicode-bidi", "plaintext"),
                    CSS.supports("unicode-bidi", "invalid-mode")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/bidi.ttf", bidi_block_font(), VIEWPORT);
        let canvas = render_frame(&mut host);

        assert_eq!(
            text_of(&mut host, "out"),
            "true,true,true,true,true,true,false"
        );
        // bidi-override rtl reverses latin spans across boundaries: b(blue) then a(red)
        assert_eq!(&pixel_at(&canvas, 12, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 37, 30)[..3], &[255, 0, 0]);
        // <bdo dir="rtl"> uses ua isolate-override: b(blue) then a(red)
        assert_eq!(&pixel_at(&canvas, 12, 90)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 37, 90)[..3], &[255, 0, 0]);
        // unicode-bidi: embed with direction: rtl creates level 1 embedding: a(red, l2) then alef(green, l1)
        assert_eq!(&pixel_at(&canvas, 12, 150)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 37, 150)[..3], &[0, 170, 0]);
        // unicode-bidi: normal ignores inline direction: rtl in ltr block: alef(green, l1) then a(red, l0)
        assert_eq!(&pixel_at(&canvas, 12, 210)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 37, 210)[..3], &[255, 0, 0]);
    }

    #[test]
    fn bidi_unicode_bidi_isolate_and_bdi_prevents_neutral_bleed() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBidi"; src: url(/fonts/bidi.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            .row { font: 50px/50px "WptBidi"; width: 200px; position: absolute; left: 0; }
            #plain { top: 0; }
            #bdi_row { top: 60px; }
            #iso_row { top: 120px; }
            .iso { unicode-bidi: isolate; }
        </style></head><body>
            <div id="plain" class="row"><span style="color:#ff0000">&#x05D0;</span><span style="color:#00aa00">1</span><span style="color:#0000ff">&#x05D1;</span></div>
            <div id="bdi_row" class="row"><bdi style="color:#ff0000">&#x05D0;</bdi><span style="color:#00aa00">1</span><bdi style="color:#0000ff">&#x05D1;</bdi></div>
            <div id="iso_row" class="row"><span class="iso" style="color:#ff0000">&#x05D0;</span><span style="color:#00aa00">1</span><span class="iso" style="color:#0000ff">&#x05D1;</span></div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/bidi.ttf", bidi_block_font(), VIEWPORT);
        let canvas = render_frame(&mut host);

        // non-isolated rtl runs bridge across the digit: bet(blue), 1(green), alef(red)
        assert_eq!(&pixel_at(&canvas, 12, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 37, 30)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 62, 30)[..3], &[255, 0, 0]);
        // <bdi> isolates prevent outer reordering: alef(red), 1(green), bet(blue)
        assert_eq!(&pixel_at(&canvas, 12, 90)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 37, 90)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 62, 90)[..3], &[0, 0, 255]);
        // explicit unicode-bidi: isolate matches <bdi>: alef(red), 1(green), bet(blue)
        assert_eq!(&pixel_at(&canvas, 12, 150)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 37, 150)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 62, 150)[..3], &[0, 0, 255]);
    }

    #[test]
    fn bidi_unicode_bidi_plaintext_and_dir_auto_per_paragraph() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBidi"; src: url(/fonts/bidi.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            .row { font: 50px/50px "WptBidi"; width: 200px; position: absolute; left: 0; }
            #auto_rtl { top: 0; }
            #auto_ltr { top: 60px; }
            #pt { top: 120px; white-space: pre; unicode-bidi: plaintext; }
        </style></head><body>
            <div id="auto_rtl" class="row" dir="auto"><span style="color:#ff0000">&#x05D0;</span><span style="color:#0000ff">A</span></div>
            <div id="auto_ltr" class="row" dir="auto"><span style="color:#00aa00">1</span><span style="color:#ff0000">A</span><span style="color:#0000ff">&#x05D0;</span></div>
            <pre id="pt" class="row"><span style="color:#ff0000">&#x05D0;</span><span style="color:#0000ff">A</span>
<span style="color:#ff0000">A</span><span style="color:#0000ff">&#x05D0;</span></pre>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/bidi.ttf", bidi_block_font(), VIEWPORT);
        let canvas = render_frame(&mut host);

        // dir="auto" starting with hebrew resolves rtl: a(blue) at x=[150..175], alef(red) at x=[175..200]
        assert_eq!(&pixel_at(&canvas, 12, 30)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 162, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 187, 30)[..3], &[255, 0, 0]);

        // dir="auto" skips weak digit '1', finds strong 'a' -> ltr left-aligned: 1(green), a(red), alef(blue)
        assert_eq!(&pixel_at(&canvas, 12, 90)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 37, 90)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 62, 90)[..3], &[0, 0, 255]);

        // unicode-bidi: plaintext resolves each hard-break paragraph independently
        // line 1 starts with hebrew -> rtl paragraph order: a(blue) to the left of alef(red)
        let mut l1_blue_x = None;
        let mut l1_red_x = None;
        for x in 0..200 {
            let p = pixel_at(&canvas, x, 150);
            if p[2] > 200 && p[0] < 40 && l1_blue_x.is_none() {
                l1_blue_x = Some(x);
            }
            if p[0] > 200 && p[2] < 40 && l1_red_x.is_none() {
                l1_red_x = Some(x);
            }
        }
        assert!(
            l1_blue_x.is_some() && l1_red_x.is_some() && l1_blue_x.unwrap() < l1_red_x.unwrap(),
            "plaintext line 1 should order A left of alef: blue={l1_blue_x:?} red={l1_red_x:?}"
        );
        // line 2 starts with latin -> ltr paragraph order: a(red) to the left of alef(blue)
        let mut l2_red_x = None;
        let mut l2_blue_x = None;
        for x in 0..200 {
            let p = pixel_at(&canvas, x, 200);
            if p[0] > 200 && p[2] < 40 && l2_red_x.is_none() {
                l2_red_x = Some(x);
            }
            if p[2] > 200 && p[0] < 40 && l2_blue_x.is_none() {
                l2_blue_x = Some(x);
            }
        }
        assert!(
            l2_red_x.is_some() && l2_blue_x.is_some() && l2_red_x.unwrap() < l2_blue_x.unwrap(),
            "plaintext line 2 should order A left of alef: red={l2_red_x:?} blue={l2_blue_x:?}"
        );
    }

    #[test]
    fn bidi_inline_background_box_and_atomic_inline_in_rtl() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBidi"; src: url(/fonts/bidi.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            .row { font: 50px/50px "WptBidi"; width: 200px; direction: rtl; position: absolute; left: 0; }
            #atomic { top: 0; }
            #ib { display: inline-block; width: 30px; height: 20px; background: #00aa00; }
            #boxed { top: 80px; }
            #dec { background: #eeeeee; border-left: 10px solid #ff8800; border-right: 10px solid #00aaaa; }
        </style></head><body>
            <div id="atomic" class="row"><span style="color:#ff0000">&#x05D0;</span><span id="ib"></span><span style="color:#0000ff">&#x05D1;</span></div>
            <div id="boxed" class="row"><span id="dec"><span style="color:#ff0000">&#x05D0;</span><span style="color:#0000ff">&#x05D1;</span></span></div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/bidi.ttf", bidi_block_font(), VIEWPORT);
        let canvas = render_frame(&mut host);

        // rtl row width 200, total 25+30+25=80 -> x=[120..200]: bet(blue 120..145), ib(green 145..175), alef(red 175..200)
        assert_eq!(&pixel_at(&canvas, 132, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 160, 30)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 187, 30)[..3], &[255, 0, 0]);

        // inline box in rtl keeps physical left border on visual left and right border on visual right
        // total width = 10 + 25 + 25 + 10 = 70 -> x=[130..200]
        assert_eq!(&pixel_at(&canvas, 135, 105)[..3], &[255, 136, 0]);
        assert_eq!(&pixel_at(&canvas, 152, 110)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 177, 110)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 195, 105)[..3], &[0, 170, 170]);
    }
}

mod opentype_indic_shaping {
    use super::*;
    use synth_ttf::{anchor, build, cov_f1, gdef_classes, ot_layout, push_u16};

    fn single_sub_f2(pairs: &[(u16, u16)]) -> Vec<u8> {
        let mut sorted = pairs.to_vec();
        sorted.sort_by_key(|&(from, _)| from);
        let froms: Vec<u16> = sorted.iter().map(|&(f, _)| f).collect();
        let cov = cov_f1(&froms);
        let mut out = Vec::new();
        push_u16(&mut out, 2);
        push_u16(&mut out, (6 + sorted.len() * 2) as u16);
        push_u16(&mut out, sorted.len() as u16);
        for &(_, to) in &sorted {
            push_u16(&mut out, to);
        }
        out.extend(cov);
        out
    }

    type LigRule<'a> = (u16, &'a [(u16, &'a [u16])]);

    fn lig_sub_f1(rules: &[LigRule<'_>]) -> Vec<u8> {
        let mut sorted: Vec<_> = rules.to_vec();
        sorted.sort_by_key(|&(first, _)| first);
        let firsts: Vec<u16> = sorted.iter().map(|&(f, _)| f).collect();
        let cov = cov_f1(&firsts);
        let cov_off = (6 + sorted.len() * 2) as u16;
        let mut set_tables = Vec::new();
        let mut set_rel = usize::from(cov_off) + cov.len();
        let mut set_offs = Vec::new();
        for &(_, ligs) in &sorted {
            set_offs.push(set_rel as u16);
            let mut st = Vec::new();
            push_u16(&mut st, ligs.len() as u16);
            let mut l_rel = 2 + ligs.len() * 2;
            let mut l_tables = Vec::new();
            for &(lig_gid, rest) in ligs {
                push_u16(&mut st, l_rel as u16);
                let mut lt = Vec::new();
                push_u16(&mut lt, lig_gid);
                push_u16(&mut lt, (rest.len() + 1) as u16);
                for &g in rest {
                    push_u16(&mut lt, g);
                }
                l_rel += lt.len();
                l_tables.push(lt);
            }
            for lt in l_tables {
                st.extend(lt);
            }
            set_rel += st.len();
            set_tables.push(st);
        }
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_u16(&mut out, cov_off);
        push_u16(&mut out, sorted.len() as u16);
        for off in set_offs {
            push_u16(&mut out, off);
        }
        out.extend(cov);
        for st in set_tables {
            out.extend(st);
        }
        out
    }

    fn mark_to_base_f1(
        mark_gid: u16,
        base_gid: u16,
        mark_anchor: (i16, i16),
        base_anchor: (i16, i16),
    ) -> Vec<u8> {
        let mc = cov_f1(&[mark_gid]);
        let bc = cov_f1(&[base_gid]);
        let mut ma = Vec::new();
        push_u16(&mut ma, 1);
        push_u16(&mut ma, 0);
        push_u16(&mut ma, 6);
        ma.extend(anchor(mark_anchor.0, mark_anchor.1));
        let mut ba = Vec::new();
        push_u16(&mut ba, 1);
        push_u16(&mut ba, 4);
        ba.extend(anchor(base_anchor.0, base_anchor.1));
        let o1 = 12_u16;
        let o2 = o1 + mc.len() as u16;
        let o3 = o2 + bc.len() as u16;
        let o4 = o3 + ma.len() as u16;
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_u16(&mut out, o1);
        push_u16(&mut out, o2);
        push_u16(&mut out, 1);
        push_u16(&mut out, o3);
        push_u16(&mut out, o4);
        out.extend(mc);
        out.extend(bc);
        out.extend(ma);
        out.extend(ba);
        out
    }

    type ScriptSpec<'a> = ([u8; 4], &'a [([u8; 4], &'a [u16])]);

    fn ot_layout_scripts(
        scripts: &[ScriptSpec<'_>],
        lookups: &[(u16, u16, Vec<Vec<u8>>)],
    ) -> Vec<u8> {
        let mut sorted: Vec<_> = scripts.to_vec();
        sorted.sort_by_key(|&(tag, _)| tag);

        let mut all_features: Vec<([u8; 4], Vec<u16>)> = Vec::new();
        let mut script_feat_indices: Vec<Vec<u16>> = Vec::new();
        for &(_, feats) in &sorted {
            let mut idxs = Vec::new();
            for &(ftag, lidxs) in feats {
                idxs.push(all_features.len() as u16);
                all_features.push((ftag, lidxs.to_vec()));
            }
            script_feat_indices.push(idxs);
        }

        let mut out = vec![0_u8; 10];
        out[0..4].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        let script_list_off = out.len() as u16;
        out[4..6].copy_from_slice(&script_list_off.to_be_bytes());
        push_u16(&mut out, sorted.len() as u16);
        let mut st_rel = 2 + sorted.len() * 6;
        let mut script_tables = Vec::new();
        for ((tag, _), fidxs) in sorted.iter().zip(script_feat_indices.iter()) {
            out.extend(tag);
            push_u16(&mut out, st_rel as u16);
            let mut st = Vec::new();
            push_u16(&mut st, 4); // defaultlangsys offset
            push_u16(&mut st, 0); // langsyscount
            push_u16(&mut st, 0); // lookuporder
            push_u16(&mut st, 0xFFFF); // reqfeatureindex
            push_u16(&mut st, fidxs.len() as u16);
            for &fi in fidxs {
                push_u16(&mut st, fi);
            }
            st_rel += st.len();
            script_tables.push(st);
        }
        for st in script_tables {
            out.extend(st);
        }

        let feature_list_off = out.len() as u16;
        out[6..8].copy_from_slice(&feature_list_off.to_be_bytes());
        push_u16(&mut out, all_features.len() as u16);
        let mut feat_tables = Vec::new();
        let mut rel = 2 + all_features.len() * 6;
        for (tag, lidxs) in &all_features {
            out.extend(tag);
            push_u16(&mut out, rel as u16);
            let mut ft = Vec::new();
            push_u16(&mut ft, 0);
            push_u16(&mut ft, lidxs.len() as u16);
            for &li in lidxs {
                push_u16(&mut ft, li);
            }
            rel += ft.len();
            feat_tables.push(ft);
        }
        for ft in feat_tables {
            out.extend(ft);
        }

        let lookup_list_off = out.len() as u16;
        out[8..10].copy_from_slice(&lookup_list_off.to_be_bytes());
        push_u16(&mut out, lookups.len() as u16);
        let mut ltables = Vec::new();
        let mut lrel = 2 + lookups.len() * 2;
        for (kind, flag, subs) in lookups {
            push_u16(&mut out, lrel as u16);
            let mut lt = Vec::new();
            push_u16(&mut lt, *kind);
            push_u16(&mut lt, *flag);
            push_u16(&mut lt, subs.len() as u16);
            let mut srel = 6 + subs.len() * 2;
            for sub in subs {
                push_u16(&mut lt, srel as u16);
                srel += sub.len();
            }
            for sub in subs {
                lt.extend(sub);
            }
            lrel += lt.len();
            ltables.push(lt);
        }
        for lt in ltables {
            out.extend(lt);
        }
        out
    }

    #[test]
    fn indic_devanagari_reph_rphf_and_prebase_matra_reordering() {
        // ka(1): adv 600 [100..500, 0..300]; ra(2): adv 600; halant(3): adv 400
        // matra i(4): adv 400 tall rect [0..300, 0..450]; reph(5): mark adv 0 [0..200, 0..150]
        let gdef = gdef_classes(&[0, 1, 1, 3, 1, 3]);
        let rphf = lig_sub_f1(&[(2, &[(5, &[3])])]);
        let gsub = ot_layout(*b"dev2", &[(*b"rphf", vec![0])], &[(4, 0, vec![rphf])]);
        let abvm = mark_to_base_f1(5, 1, (100, 0), (300, 450));
        let gpos = ot_layout(*b"dev2", &[(*b"abvm", vec![0])], &[(4, 0, vec![abvm])]);
        let ttf = build(
            &[(0x0915, 1), (0x0930, 2), (0x094D, 3), (0x093F, 4)],
            &[
                (500, None),
                (600, Some((100, 0, 500, 300))),
                (600, Some((100, 0, 500, 300))),
                (400, Some((0, 0, 200, 100))),
                (400, Some((0, 0, 300, 450))),
                (0, Some((0, 0, 200, 150))),
            ],
            Some(gdef),
            Some(gsub),
            Some(gpos),
        );

        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptDeva"; src: url(/fonts/deva.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            .s { font: 100px/100px "WptDeva"; color: #000000; position: absolute; left: 20px; display: inline-block; }
            #reph { top: 20px; }
            #matra { top: 140px; }
            #both { left: 180px; top: 20px; }
        </style></head><body>
            <span id="reph" class="s">&#x0930;&#x094D;&#x0915;</span>
            <span id="matra" class="s">&#x0915;&#x093F;</span>
            <span id="both" class="s">&#x0930;&#x094D;&#x0915;&#x093F;</span>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [w("reph"), w("matra"), w("both")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/deva.ttf", ttf, VIEWPORT);
        let canvas = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "60,100,100");

        // #reph baseline y=100: ka at x=[30..70], y=[70..100]; reph moved after ka and attached above at x=[40..60], y=[40..55]
        assert!(pixel_at(&canvas, 50, 85)[0] < 40, "ka base should paint");
        assert!(
            pixel_at(&canvas, 50, 48)[0] < 40,
            "reph should reorder after ka and attach via abvm"
        );

        // #matra baseline y=220: pre-base matra i reordered first at x=[20..50], tall y=[175..220]; ka at x=[70..110], y=[190..220]
        assert!(
            pixel_at(&canvas, 35, 182)[0] < 40,
            "tall pre-base matra i should paint to the left of ka"
        );
        assert_eq!(&pixel_at(&canvas, 90, 182)[..3], &[255, 255, 255]);
        assert!(
            pixel_at(&canvas, 90, 205)[0] < 40,
            "ka should paint after reordered pre-base matra i"
        );

        // #both baseline y=100, left=180: matra i at x=[180..210], ka at x=[230..270], reph above ka at x=[240..260], y=[40..55]
        assert!(pixel_at(&canvas, 195, 62)[0] < 40, "matra i on left");
        assert!(pixel_at(&canvas, 250, 85)[0] < 40, "ka in middle");
        assert!(pixel_at(&canvas, 250, 48)[0] < 40, "reph above ka");
    }

    #[test]
    fn indic_devanagari_half_blwf_pstf_and_conjunct_pres_abvs_blws_psts() {
        let half = lig_sub_f1(&[(1, &[(9, &[3])])]); // ka + halant -> ka_half(9)
        let blwf = lig_sub_f1(&[(3, &[(11, &[4])])]); // halant + ra -> ra_blwf(11)
        let pstf = lig_sub_f1(&[(3, &[(12, &[5])])]); // halant + ya -> ya_pstf(12)
        let pres = lig_sub_f1(&[(9, &[(10, &[2])])]); // ka_half + ssa -> kssa(10)
        let blws = lig_sub_f1(&[(1, &[(13, &[11])])]); // ka + ra_blwf -> ka_ra_blws(13)
        let abvs = lig_sub_f1(&[(1, &[(14, &[7])])]); // ka + matra_e -> ka_e_abvs(14)
        let psts = lig_sub_f1(&[(1, &[(15, &[12])])]); // ka + ya_pstf -> ka_ya_psts(15)

        let gsub = ot_layout(
            *b"dev2",
            &[
                (*b"blwf", vec![1]),
                (*b"half", vec![0]),
                (*b"pstf", vec![2]),
                (*b"pres", vec![3]),
                (*b"abvs", vec![5]),
                (*b"blws", vec![4]),
                (*b"psts", vec![6]),
            ],
            &[
                (4, 0, vec![half]),
                (4, 0, vec![blwf]),
                (4, 0, vec![pstf]),
                (4, 0, vec![pres]),
                (4, 0, vec![blws]),
                (4, 0, vec![abvs]),
                (4, 0, vec![psts]),
            ],
        );
        let ttf = build(
            &[
                (0x0915, 1), // ka
                (0x0937, 2), // ssa
                (0x094D, 3), // halant
                (0x0930, 4), // ra
                (0x092F, 5), // ya
                (0x0941, 6), // matra u
                (0x0947, 7), // matra e
                (0x093E, 8), // matra aa
            ],
            &[
                (500, None),
                (600, Some((0, 0, 500, 300))), // 1 ka
                (600, Some((0, 0, 500, 300))), // 2 ssa
                (400, Some((0, 0, 200, 100))), // 3 halant
                (600, Some((0, 0, 500, 300))), // 4 ra
                (600, Some((0, 0, 500, 300))), // 5 ya
                (300, Some((0, 0, 200, 100))), // 6 matra u
                (300, Some((0, 0, 200, 100))), // 7 matra e
                (300, Some((0, 0, 200, 100))), // 8 matra aa
                (400, Some((0, 0, 350, 300))), // 9 ka_half
                (700, Some((0, 0, 650, 300))), // 10 kssa (half + pres)
                (100, Some((0, 0, 100, 100))), // 11 ra_blwf
                (300, Some((0, 0, 250, 300))), // 12 ya_pstf
                (650, Some((0, 0, 600, 300))), // 13 ka_ra_blws (blwf + blws)
                (550, Some((0, 0, 500, 300))), // 14 ka_e_abvs (abvs)
                (750, Some((0, 0, 700, 300))), // 15 ka_ya_psts (pstf + psts)
            ],
            None,
            Some(gsub),
            None,
        );

        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptConj"; src: url(/fonts/conj.ttf); }
            * { margin: 0; padding: 0; }
            span { font: 100px/100px "WptConj"; display: inline-block; }
        </style></head><body>
            <span id="kssa">&#x0915;&#x094D;&#x0937;</span>
            <span id="half_only">&#x0915;&#x094D;&#x0915;</span>
            <span id="blw">&#x0915;&#x094D;&#x0930;</span>
            <span id="abv">&#x0915;&#x0947;</span>
            <span id="pst">&#x0915;&#x094D;&#x092F;</span>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("kssa"), w("half_only"), w("blw"), w("abv"), w("pst")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/conj.ttf", ttf, VIEWPORT);
        let _ = render_frame(&mut host);
        // kssa: 70 (half+pres); half_only: 40+60=100; blw: 65 (blwf+blws); abv: 55 (abvs); pst: 75 (pstf+psts)
        assert_eq!(text_of(&mut host, "out"), "70,100,65,55,75");
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn build_dev2_zwnj_font() -> Vec<u8> {
        // dev2 font: half (ka+halant->ka_half 400) + pres (ka_half+ssa->kssa 700)
        let half = lig_sub_f1(&[(1, &[(4, &[3])])]);
        let pres = lig_sub_f1(&[(4, &[(5, &[2])])]);
        let gsub_v2 = ot_layout(
            *b"dev2",
            &[(*b"half", vec![0]), (*b"pres", vec![1])],
            &[(4, 0, vec![half]), (4, 0, vec![pres])],
        );
        build(
            &[(0x0915, 1), (0x0937, 2), (0x094D, 3)],
            &[
                (500, None),
                (600, Some((0, 0, 500, 300))),
                (600, Some((0, 0, 500, 300))),
                (400, Some((0, 0, 200, 100))),
                (400, Some((0, 0, 350, 300))),
                (700, Some((0, 0, 650, 300))),
            ],
            None,
            Some(gsub_v2),
            None,
        )
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn build_deva_v1_font() -> Vec<u8> {
        // legacy deva v1 font: blwf matches ra(2) + halant(3) -> ra_v1(4, adv 100) after v1 h+c swap
        let blwf_v1 = lig_sub_f1(&[(2, &[(4, &[3])])]);
        let gsub_v1 = ot_layout(*b"deva", &[(*b"blwf", vec![0])], &[(4, 0, vec![blwf_v1])]);
        build(
            &[(0x0915, 1), (0x0930, 2), (0x094D, 3)],
            &[
                (500, None),
                (600, Some((0, 0, 500, 300))),
                (600, Some((0, 0, 500, 300))),
                (400, Some((0, 0, 200, 100))),
                (100, Some((0, 0, 100, 100))),
            ],
            None,
            Some(gsub_v1),
            None,
        )
    }

    #[test]
    fn indic_devanagari_zwnj_blocks_conjunct_and_v1_deva_fallback() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptV2"; src: url(/fonts/v2.ttf); }
            @font-face { font-family: "WptV1"; src: url(/fonts/v1.ttf); }
            * { margin: 0; padding: 0; }
            .v2 { font: 100px/100px "WptV2"; display: inline-block; }
            .v1 { font: 100px/100px "WptV1"; display: inline-block; }
        </style></head><body>
            <span id="lig" class="v2">&#x0915;&#x094D;&#x0937;</span>
            <span id="zwnj" class="v2">&#x0915;&#x094D;&#x200C;&#x0937;</span>
            <span id="zwj" class="v2">&#x0915;&#x094D;&#x200D;</span>
            <span id="deva_v1" class="v1">&#x0915;&#x094D;&#x0930;</span>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("lig"), w("zwnj"), w("zwj"), w("deva_v1")
                ].join(",");
            </script>
        </body></html>"#;

        let mut resources = bundle(html);
        resources
            .insert("/fonts/v2.ttf", "font/ttf", build_dev2_zwnj_font())
            .expect("v2 font");
        resources
            .insert("/fonts/v1.ttf", "font/ttf", build_deva_v1_font())
            .expect("v1 font");
        let mut host = EngineHost::new(Browser::new(resources), VIEWPORT);
        host.navigate("https://app.ceri.invalid/index.html")
            .expect("page should load");
        let _ = render_frame(&mut host);
        // lig: 70; zwnj blocks half+pres (60+40+60=160); trailing halant+zwj forces half (40); deva v1: ka(60)+ra_v1(10)=70
        assert_eq!(text_of(&mut host, "out"), "70,160,40,70");
    }

    #[test]
    fn indic_devanagari_coexists_with_arabic_and_latin_shaping() {
        // multi-script font supporting latn (liga), arab (init/fina), and dev2 (half/pres) simultaneously
        let latin_liga = lig_sub_f1(&[(1, &[(3, &[2])])]); // f(1) + i(2) -> fi(3, adv 700)
        let arab_init = single_sub_f2(&[(4, 5)]); // beh(4, 600) -> init(5, 400)
        let arab_fina = single_sub_f2(&[(4, 6)]); // beh(4, 600) -> fina(6, 450)
        let deva_half = lig_sub_f1(&[(7, &[(10, &[9])])]); // ka(7) + halant(9) -> ka_half(10, 400)
        let deva_pres = lig_sub_f1(&[(10, &[(11, &[8])])]); // ka_half(10) + ssa(8) -> kssa(11, 700)

        let gsub = ot_layout_scripts(
            &[
                (*b"arab", &[(*b"init", &[1]), (*b"fina", &[2])]),
                (*b"dev2", &[(*b"half", &[3]), (*b"pres", &[4])]),
                (*b"latn", &[(*b"liga", &[0])]),
            ],
            &[
                (4, 0, vec![latin_liga]),
                (1, 0, vec![arab_init]),
                (1, 0, vec![arab_fina]),
                (4, 0, vec![deva_half]),
                (4, 0, vec![deva_pres]),
            ],
        );
        let ttf = build(
            &[
                (b'f' as u16, 1),
                (b'i' as u16, 2),
                (0x0628, 4), // arabic beh
                (0x0915, 7), // devanagari ka
                (0x0937, 8), // devanagari ssa
                (0x094D, 9), // devanagari halant
            ],
            &[
                (500, None),
                (500, Some((0, 0, 400, 300))), // 1 f
                (500, Some((0, 0, 400, 300))), // 2 i
                (700, Some((0, 0, 600, 300))), // 3 fi
                (600, Some((0, 0, 500, 300))), // 4 beh isolated
                (400, Some((0, 0, 350, 300))), // 5 beh init
                (450, Some((0, 0, 400, 300))), // 6 beh fina
                (600, Some((0, 0, 500, 300))), // 7 ka
                (600, Some((0, 0, 500, 300))), // 8 ssa
                (400, Some((0, 0, 200, 100))), // 9 halant
                (400, Some((0, 0, 350, 300))), // 10 ka_half
                (700, Some((0, 0, 650, 300))), // 11 kssa
            ],
            None,
            Some(gsub),
            None,
        );

        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptMulti"; src: url(/fonts/multi.ttf); }
            * { margin: 0; padding: 0; }
            span { font: 100px/100px "WptMulti"; display: inline-block; }
        </style></head><body>
            <span id="lat">fi</span>
            <span id="arb" dir="rtl">&#x0628;&#x0628;</span>
            <span id="dev">&#x0915;&#x094D;&#x0937;</span>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [w("lat"), w("arb"), w("dev")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/multi.ttf", ttf, VIEWPORT);
        let _ = render_frame(&mut host);
        // latn fi: 70; arab init+fina: 40+45=85; dev2 half+pres: 70
        assert_eq!(text_of(&mut host, "out"), "70,85,70");
    }
}

mod margin_collapse_empty_blocks {
    use super::*;

    #[test]
    fn margin_collapse_empty_block_self_collapses_between_siblings() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #a { height: 20px; margin-bottom: 25px; }
            #empty { margin-top: 40px; margin-bottom: 15px; }
            #b { height: 20px; margin-top: 10px; margin-bottom: 10px; }
            #e1 { margin-top: 30px; margin-bottom: 5px; }
            #e2 { margin-top: 8px; margin-bottom: 50px; }
            #e3 { margin-top: 20px; margin-bottom: 15px; }
            #c { height: 20px; margin-top: 12px; }
        </style></head><body>
            <div id="a"></div>
            <div id="empty"></div>
            <div id="b"></div>
            <div id="e1"></div>
            <div id="e2"></div>
            <div id="e3"></div>
            <div id="c"></div>
            <div id="out"></div>
            <script>
                const y = id => Math.round(document.getElementById(id).getBoundingClientRect().top);
                document.getElementById("out").textContent = [y("a"), y("b"), y("c")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // a: 0..20; gap(a,b) = max(25,40,15,10) = 40 -> b: 60..80
        // gap(b,c) = max(10,30,5,8,50,20,15,12) = 50 -> c: 130..150
        assert_eq!(text_of(&mut host, "out"), "0,60,130");
    }

    #[test]
    fn margin_collapse_empty_block_positive_and_negative_margins() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #a { height: 20px; margin-bottom: 30px; }
            #e1 { margin-top: 20px; margin-bottom: -10px; }
            #b { height: 30px; margin-top: 15px; margin-bottom: -5px; }
            #e2 { margin-top: -15px; margin-bottom: -25px; }
            #c { height: 30px; margin-top: -10px; margin-bottom: 40px; }
            #e3 { margin-top: -12px; margin-bottom: -18px; }
            #d { height: 20px; margin-top: 10px; }
        </style></head><body>
            <div id="a"></div>
            <div id="e1"></div>
            <div id="b"></div>
            <div id="e2"></div>
            <div id="c"></div>
            <div id="e3"></div>
            <div id="d"></div>
            <div id="out"></div>
            <script>
                const y = id => Math.round(document.getElementById(id).getBoundingClientRect().top);
                document.getElementById("out").textContent = [y("b"), y("c"), y("d")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // a: 0..20; max(30,20,15)+min(-10) = 20 -> b: 40..70
        // min(-5,-15,-25,-10) = -25 -> c: 45..75
        // max(40,10)+min(-12,-18) = 22 -> d: 97..117
        assert_eq!(text_of(&mut host, "out"), "40,45,97");
    }

    #[test]
    fn margin_collapse_nested_empty_blocks_and_parent_edge_pass_through() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #lead_wrap { margin-top: 15px; }
            #lead_empty { margin-top: 30px; margin-bottom: 45px; }
            #lead_child { height: 20px; margin-top: 10px; margin-bottom: 10px; }
            #nest_o { margin: 25px 0; }
            #nest_m { margin: 35px 0; }
            #nest_i { margin: 15px 0; }
            #after_nest { height: 20px; margin-top: 5px; }
            #bordered { border-top: 2px solid #000; border-bottom: 2px solid #000; }
            #bordered_empty { margin-top: 30px; margin-bottom: 20px; }
            #bot_only { border-bottom: 2px solid #000; }
            #bot_empty { margin-top: 25px; margin-bottom: 40px; }
        </style></head><body>
            <div id="lead_wrap">
                <div id="lead_empty"></div>
                <div id="lead_child"></div>
            </div>
            <div id="nest_o"><div id="nest_m"><div id="nest_i"></div></div></div>
            <div id="after_nest"></div>
            <div id="bordered"><div id="bordered_empty"></div></div>
            <div id="bot_only"><div id="bot_empty"></div></div>
            <div id="out"></div>
            <script>
                const r = id => document.getElementById(id).getBoundingClientRect();
                document.getElementById("out").textContent = [
                    Math.round(r("lead_wrap").top),
                    Math.round(r("lead_child").top),
                    Math.round(r("after_nest").top),
                    Math.round(r("bordered").height),
                    Math.round(r("bot_only").top - r("bordered").bottom),
                    Math.round(r("bot_only").height)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // lead_wrap/lead_child collapse through top: max(15,30,45,10) = 45; lead_child ends at 65
        // nested empty chain between lead_child(mb:10) and after_nest(mt:5): max(10,25,35,15,5) = 35 -> after_nest at 100
        // bordered contains self-collapsing child: content height max(30,20) = 30 + 4 border = 34
        // bot_only collapses child margin max(25,40)=40 through its open top edge, leaving 2px border-bottom height
        assert_eq!(text_of(&mut host, "out"), "45,45,100,34,40,2");
    }

    #[test]
    fn margin_collapse_barriers_prevent_self_collapsing() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            .row { height: 10px; }
            .m { margin-top: 20px; margin-bottom: 30px; }
            #b_border { border-top: 1px solid #000; }
            #b_pad { padding-top: 1px; }
            #b_minh { min-height: 1px; }
            #b_bfc { overflow: hidden; }
            #b_flow { display: flow-root; }
            #zero_h { height: 0px; }
        </style></head><body>
            <div id="r0" class="row"></div><div id="b_border" class="m"></div>
            <div id="r1" class="row"></div><div id="b_pad" class="m"></div>
            <div id="r2" class="row"></div><div id="b_minh" class="m"></div>
            <div id="r3" class="row"></div><div id="b_bfc" class="m"></div>
            <div id="r4" class="row"></div><div id="b_flow" class="m"></div>
            <div id="r5" class="row"></div><div id="zero_h" class="m"></div>
            <div id="r6" class="row"></div>
            <div id="out"></div>
            <script>
                const gap = (a, b) => Math.round(
                    document.getElementById(b).getBoundingClientRect().top -
                    document.getElementById(a).getBoundingClientRect().bottom
                );
                document.getElementById("out").textContent = [
                    gap("r0", "r1"),
                    gap("r1", "r2"),
                    gap("r2", "r3"),
                    gap("r3", "r4"),
                    gap("r4", "r5"),
                    gap("r5", "r6")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // border(1), padding(1), min-height(1) -> 20+1+30=51; overflow:hidden and flow-root establish bfc -> 20+0+30=50
        // explicit height: 0px without barriers still self-collapses -> max(20,30)=30
        assert_eq!(text_of(&mut host, "out"), "51,51,51,50,50,30");
    }
}

mod table_border_collapse_and_columns {
    use super::*;

    #[test]
    fn table_border_collapse_hidden_and_width_conflict_priority() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            table { border-collapse: collapse; table-layout: fixed; position: absolute; left: 20px; }
            td { width: 80px; height: 40px; background: #ffffff; }
            #t_hid { top: 20px; }
            #h1 { border-right: 10px solid #ff0000; }
            #h2 { border-left: 1px hidden #0000ff; }
            #t_wid { top: 100px; }
            #w1 { border-right: 2px solid #ff0000; }
            #w2 { border-left: 10px solid #0000ff; }
        </style></head><body>
            <table id="t_hid"><tr><td id="h1"></td><td id="h2"></td></tr></table>
            <table id="t_wid"><tr><td id="w1"></td><td id="w2"></td></tr></table>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        // hidden suppresses the competing 10px red solid border across the entire shared seam
        for x in 90..112 {
            assert_eq!(
                &pixel_at(&canvas, x, 40)[..3],
                &[255, 255, 255],
                "hidden border must suppress red at x={x}"
            );
        }
        // wider 10px blue beats 2px red with zero red bleed across the shared seam
        let mut blue_px = 0;
        for x in 90..112 {
            let p = pixel_at(&canvas, x, 120);
            assert!(
                !(p[0] > 180 && p[2] < 60),
                "losing 2px red border bled at x={x}: {p:?}"
            );
            if p[2] > 200 && p[0] < 40 {
                blue_px += 1;
            }
        }
        assert!(blue_px >= 8, "expected ~10px blue border, got {blue_px}");
    }

    #[test]
    fn table_border_collapse_style_priority_chain() {
        // loser placed on left, higher-priority winner placed on right so ltr left-tiebreak cannot mask bugs
        let pairs = [
            ("solid", "double"),
            ("dashed", "solid"),
            ("dotted", "dashed"),
            ("ridge", "dotted"),
            ("outset", "ridge"),
            ("groove", "outset"),
            ("inset", "groove"),
        ];
        let mut rows = String::new();
        for (idx, (loser, winner)) in pairs.iter().enumerate() {
            let top = 10 + idx * 38;
            rows.push_str(&format!(
                r#"<table style="top:{top}px"><tr>
                    <td style="border-right: 8px {loser} #0000ff"></td>
                    <td style="border-left: 8px {winner} #ff0000"></td>
                </tr></table>"#
            ));
        }
        let html = format!(
            r#"<!doctype html><html><head><style>
                * {{ margin: 0; padding: 0; box-sizing: border-box; }}
                body {{ background: #ffffff; }}
                table {{ border-collapse: collapse; table-layout: fixed; position: absolute; left: 20px; }}
                td {{ width: 60px; height: 28px; background: #ffffff; }}
            </style></head><body>{rows}</body></html>"#
        );

        let mut host = open_host(&html, VIEWPORT);
        let canvas = render_frame(&mut host);

        for (idx, (loser, winner)) in pairs.iter().enumerate() {
            let y0 = (10 + idx * 38) as u32;
            let mut saw_red_tone = false;
            let mut saw_blue_tone = false;
            for y in (y0 + 2)..(y0 + 26) {
                for x in 72..88 {
                    let p = pixel_at(&canvas, x, y);
                    if i16::from(p[0]) > i16::from(p[2]) + 60 {
                        saw_red_tone = true;
                    }
                    if i16::from(p[2]) > i16::from(p[0]) + 60 {
                        saw_blue_tone = true;
                    }
                }
            }
            assert!(
                saw_red_tone && !saw_blue_tone,
                "style priority {winner} > {loser} failed: red={saw_red_tone} blue={saw_blue_tone}"
            );
        }
    }

    #[test]
    fn table_border_collapse_element_priority_and_tie_breakers() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            table { border-collapse: collapse; table-layout: fixed; position: absolute; }
            td { width: 50px; height: 30px; background: #ffffff; }

            /* element priority chain: td > tr > tbody > col > colgroup > table */
            #e1 { left: 10px; top: 10px; }
            #e1 tr { border-top: 8px solid #0000ff; }
            #e1 td { border-top: 8px solid #ff0000; }

            #e2 { left: 80px; top: 10px; }
            #e2 tbody { border-top: 8px solid #0000ff; }
            #e2 tr { border-top: 8px solid #00aa00; }

            #e3 { left: 150px; top: 10px; }
            #e3 col { border-top: 8px solid #0000ff; }
            #e3 tbody { border-top: 8px solid #ff8800; }

            #e4 { left: 220px; top: 10px; }
            #e4 colgroup { border-top: 8px solid #0000ff; }
            #e4 col { border-top: 8px solid #aa00aa; }

            #e5 { left: 290px; top: 10px; border-top: 8px solid #0000ff; }
            #e5 colgroup { border-top: 8px solid #00aaaa; }

            /* same-element tie breakers: ltr left wins, rtl right wins, vertical top wins */
            #t_ltr { left: 10px; top: 90px; direction: ltr; }
            #t_rtl { left: 150px; top: 90px; direction: rtl; }
            #t_ver { left: 290px; top: 90px; }
        </style></head><body>
            <table id="e1"><tbody><tr><td></td></tr></tbody></table>
            <table id="e2"><tbody><tr><td></td></tr></tbody></table>
            <table id="e3"><colgroup><col></colgroup><tbody><tr><td></td></tr></tbody></table>
            <table id="e4"><colgroup><col></colgroup><tbody><tr><td></td></tr></tbody></table>
            <table id="e5"><colgroup><col></colgroup><tbody><tr><td></td></tr></tbody></table>

            <table id="t_ltr"><tr>
                <td style="border-right: 8px solid #ff0000"></td>
                <td style="border-left: 8px solid #0000ff"></td>
            </tr></table>
            <table id="t_rtl"><tr>
                <td style="border-left: 8px solid #ff0000"></td>
                <td style="border-right: 8px solid #0000ff"></td>
            </tr></table>
            <table id="t_ver">
                <tr><td style="border-bottom: 8px solid #ff0000"></td></tr>
                <tr><td style="border-top: 8px solid #0000ff"></td></tr>
            </table>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        let has_color_near = |x0: u32, y0: u32, w: u32, h: u32, target: [u8; 3]| -> bool {
            for y in y0..(y0 + h) {
                for x in x0..(x0 + w) {
                    if pixel_at(&canvas, x, y)[..3] == target {
                        return true;
                    }
                }
            }
            false
        };

        assert!(has_color_near(20, 6, 30, 12, [255, 0, 0]), "td > tr");
        assert!(has_color_near(90, 6, 30, 12, [0, 170, 0]), "tr > tbody");
        assert!(has_color_near(160, 6, 30, 12, [255, 136, 0]), "tbody > col");
        assert!(
            has_color_near(230, 6, 30, 12, [170, 0, 170]),
            "col > colgroup"
        );
        assert!(
            has_color_near(300, 6, 30, 12, [0, 170, 170]),
            "colgroup > table"
        );

        // ltr seam at x~60: left red wins over right blue
        assert!(has_color_near(54, 98, 12, 14, [255, 0, 0]));
        assert!(!has_color_near(54, 98, 12, 14, [0, 0, 255]));
        // rtl seam at x~200: first logical (right) cell red wins over second (left) cell blue
        assert!(has_color_near(194, 98, 12, 14, [255, 0, 0]));
        assert!(!has_color_near(194, 98, 12, 14, [0, 0, 255]));
        // vertical seam at y~120: top red wins over bottom blue
        assert!(has_color_near(300, 114, 30, 12, [255, 0, 0]));
        assert!(!has_color_near(300, 114, 30, 12, [0, 0, 255]));
    }

    #[test]
    fn table_border_collapse_colspan_rowspan_per_segment_resolution() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            table { border-collapse: collapse; table-layout: fixed; position: absolute; top: 20px; }
            td { width: 60px; height: 40px; background: #ffffff; }
            #t_col { left: 20px; }
            #t_row { left: 180px; }
        </style></head><body>
            <table id="t_col">
                <tr><td colspan="2" style="border-bottom: 6px solid #00aa00"></td></tr>
                <tr>
                    <td style="border-top: 10px solid #ff0000"></td>
                    <td style="border-top: 2px solid #0000ff"></td>
                </tr>
            </table>
            <table id="t_row">
                <tr>
                    <td rowspan="2" style="border: 6px solid #0000ff"></td>
                    <td style="border: 6px solid #0000ff; border-bottom: 6px solid #ff0000"></td>
                </tr>
                <tr>
                    <td style="border: 6px solid #0000ff; border-top: 6px solid #ff0000"></td>
                </tr>
            </table>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        // #t_col seam at y~60: left segment (x=50) red 10px beats green 6px; right segment (x=110) green 6px beats blue 2px
        let left_has_red = (54..68).any(|y| pixel_at(&canvas, 50, y)[..3] == [255, 0, 0]);
        let right_has_green = (54..68).any(|y| pixel_at(&canvas, 110, y)[..3] == [0, 170, 0]);
        let right_has_blue = (54..68).any(|y| pixel_at(&canvas, 110, y)[..3] == [0, 0, 255]);
        assert!(left_has_red, "left colspan segment should resolve to red");
        assert!(
            right_has_green && !right_has_blue,
            "right colspan segment should resolve to green without blue bleed"
        );

        // #t_row rowspan=2 cell interior at x=210, y~60 stays white while adjacent col 1 seam at x=270 paints red
        for y in 52..68 {
            assert_eq!(
                &pixel_at(&canvas, 210, y)[..3],
                &[255, 255, 255],
                "rowspan interior must stay free of borders at y={y}"
            );
        }
        assert!(
            (54..68).any(|y| pixel_at(&canvas, 270, y)[..3] == [255, 0, 0]),
            "adjacent non-spanned row seam should paint red"
        );
    }

    #[test]
    fn table_col_and_colgroup_widths_fixed_and_auto_layout() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            table { border-collapse: collapse; }
            td { height: 20px; }
            #t1 { table-layout: fixed; width: 300px; }
            #t2 { table-layout: fixed; width: 240px; }
            #t3 { table-layout: fixed; width: 200px; }
            #t4 { table-layout: auto; width: 300px; }
        </style></head><body>
            <table id="t1">
                <colgroup><col style="width:60px"><col style="width:140px"><col></colgroup>
                <tr><td id="f0" style="width:120px"></td><td id="f1"></td><td id="f2"></td></tr>
            </table>
            <table id="t2">
                <colgroup span="2" style="width:70px"></colgroup><col style="width:100px">
                <tr><td id="g0"></td><td id="g1"></td><td id="g2"></td></tr>
            </table>
            <table id="t3">
                <colgroup span="3" style="width:99px"><col style="width:50px"><col style="width:150px"></colgroup>
                <tr><td id="i0"></td><td id="i1"></td></tr>
            </table>
            <table id="t4">
                <col style="width:120px"><col style="width:30%"><col>
                <tr><td id="a0">x</td><td id="a1">x</td><td id="a2">x</td></tr>
            </table>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("f0"), w("f1"), w("f2"),
                    w("g0"), w("g1"), w("g2"),
                    w("i0"), w("i1"),
                    w("a0"), w("a1"), w("a0") + w("a1") + w("a2")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        let vals: Vec<i32> = text_of(&mut host, "out")
            .split(',')
            .map(|s| s.parse::<i32>().expect("width int"))
            .collect();
        // fixed <col> beats row 0 cell width: 60, 140, 100
        assert_eq!(&vals[0..3], &[60, 140, 100]);
        // <colgroup span="2"> applies to first two columns: 70, 70, 100
        assert_eq!(&vals[3..6], &[70, 70, 100]);
        // <colgroup span> ignored when <col> children exist: 50, 150
        assert_eq!(&vals[6..8], &[50, 150]);
        // auto layout honors <col> px and % widths within 300px table
        assert!(vals[8] >= 120, "auto col0 px width: {}", vals[8]);
        assert!(vals[9] >= 90, "auto col1 % width: {}", vals[9]);
        assert_eq!(vals[10], 300);
    }
}

mod overflow_rounded_positioned_clip {
    use super::*;

    #[test]
    fn overflow_rounded_clip_positioned_descendants_paint_and_hit_test() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; height: 300px; }
            #clip {
                position: relative;
                width: 120px; height: 120px;
                border-radius: 40px;
                overflow: hidden;
                background: #ffffff;
            }
            #rel {
                position: relative; z-index: 1;
                width: 120px; height: 120px;
                background: #0000ff;
            }
            #abs {
                position: absolute; left: 0; top: 0; z-index: 2;
                width: 120px; height: 120px;
                background: #ff0000;
            }
        </style></head><body>
            <div id="clip">
                <div id="rel"></div>
                <div id="abs"></div>
            </div>
            <div id="out"></div>
            <script>
                const hit = (x, y) => {
                    const el = document.elementFromPoint(x, y);
                    return el ? (el.id || el.tagName) : "none";
                };
                document.getElementById("out").textContent = [
                    hit(6, 6), hit(114, 6), hit(6, 114), hit(114, 114), hit(60, 60)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        // all four corners outside r=40 must clip both z-index positioned descendants
        for (x, y) in [(6, 6), (114, 6), (6, 114), (114, 114)] {
            assert_eq!(
                &pixel_at(&canvas, x, y)[..3],
                &[255, 255, 255],
                "corner ({x},{y}) must be clipped"
            );
        }
        assert_eq!(&pixel_at(&canvas, 60, 60)[..3], &[255, 0, 0]);
        assert_eq!(text_of(&mut host, "out"), "BODY,BODY,BODY,BODY,abs");
    }

    #[test]
    fn overflow_rounded_clip_stacking_context_border_inset_and_nested_clippers() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; height: 300px; }
            #sc_clip {
                position: relative; z-index: 1;
                width: 120px; height: 120px;
                border: 12px solid #00aa00;
                border-radius: 40px;
                overflow: hidden;
                background: #ffffff;
            }
            #inner {
                position: absolute; left: -12px; top: -12px; z-index: 5;
                width: 120px; height: 120px;
                background: #ff0000;
            }
            #outer_n {
                position: absolute; left: 160px; top: 0;
                width: 120px; height: 120px;
                border-radius: 40px;
                overflow: hidden;
                background: #ffffff;
            }
            #inner_n {
                position: relative; left: 30px; top: 0;
                width: 120px; height: 120px;
                border-radius: 40px;
                overflow: hidden;
            }
            #nested_abs {
                position: absolute; left: -30px; top: 0; z-index: 3;
                width: 150px; height: 120px;
                background: #0000ff;
            }
        </style></head><body>
            <div id="sc_clip"><div id="inner"></div></div>
            <div id="outer_n"><div id="inner_n"><div id="nested_abs"></div></div></div>
            <div id="out"></div>
            <script>
                const hit = (x, y) => {
                    const el = document.elementFromPoint(x, y);
                    return el ? (el.id || el.tagName) : "none";
                };
                document.getElementById("out").textContent = [
                    hit(4, 4), hit(60, 6), hit(16, 16), hit(60, 60),
                    hit(196, 6), hit(274, 6), hit(230, 60)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        // #sc_clip: (4,4) outside outer r=40 white; (60,6) & (16,16) in green border outside padding r=28; (60,60) red
        assert_eq!(&pixel_at(&canvas, 4, 4)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 60, 6)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 16, 16)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 60, 60)[..3], &[255, 0, 0]);

        // nested clippers: (196,6) clipped by inner_n top-left curve; (274,6) clipped by outer_n top-right curve; (230,60) blue
        assert_eq!(&pixel_at(&canvas, 196, 6)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 274, 6)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 230, 60)[..3], &[0, 0, 255]);

        assert_eq!(
            text_of(&mut host, "out"),
            "BODY,sc_clip,sc_clip,inner,outer_n,BODY,nested_abs"
        );
    }

    #[test]
    fn overflow_rounded_clip_transformed_and_translucent_positioned_descendants() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            .clip {
                position: absolute; top: 20px;
                width: 100px; height: 100px;
                border-radius: 36px;
                overflow: hidden;
                background: #ffffff;
            }
            #c1 { left: 10px; }
            #c2 { left: 130px; }
            #c3 { left: 250px; }
            .child { position: absolute; left: 0; top: 0; width: 100px; height: 100px; }
            #op { opacity: 0.5; background: #ff0000; }
            #tr { transform: translate(0px, 0px); background: #0000ff; }
            #fl { filter: brightness(1); background: #00aa00; }
        </style></head><body>
            <div id="c1" class="clip"><div id="op" class="child"></div></div>
            <div id="c2" class="clip"><div id="tr" class="child"></div></div>
            <div id="c3" class="clip"><div id="fl" class="child"></div></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        // corners outside r=36 stay white across opacity, transform, and filter layers
        assert_eq!(&pixel_at(&canvas, 14, 24)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 134, 24)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 254, 24)[..3], &[255, 255, 255]);

        // centers paint their respective layers cleanly
        let p1 = pixel_at(&canvas, 60, 70);
        assert!(
            p1[0] > 240 && p1[1] > 110 && p1[1] < 145 && p1[2] > 110 && p1[2] < 145,
            "translucent child center: {p1:?}"
        );
        assert_eq!(&pixel_at(&canvas, 180, 70)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 300, 70)[..3], &[0, 170, 0]);
    }

    #[test]
    fn overflow_single_axis_clip_with_border_radius_keeps_visible_axis() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; height: 300px; }
            #xclip {
                position: relative; left: 40px; top: 60px;
                width: 100px; height: 100px;
                border-radius: 28px;
                overflow-x: clip;
                overflow-y: visible;
                background: #eeeeee;
            }
            #tall {
                position: absolute; left: -20px; top: -30px; z-index: 2;
                width: 140px; height: 160px;
                background: #ff0000;
            }
        </style></head><body>
            <div id="xclip"><div id="tall"></div></div>
            <div id="out"></div>
            <script>
                const hit = (x, y) => {
                    const el = document.elementFromPoint(x, y);
                    return el ? (el.id || el.tagName) : "none";
                };
                document.getElementById("out").textContent = [
                    hit(30, 100), hit(150, 100), hit(90, 45), hit(90, 175)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);

        // clipped horizontally outside x=[40..140]
        assert_eq!(&pixel_at(&canvas, 30, 100)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 150, 100)[..3], &[255, 255, 255]);
        // visible vertically above y=60 and below y=160
        assert_eq!(&pixel_at(&canvas, 90, 45)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 90, 175)[..3], &[255, 0, 0]);
        assert_eq!(text_of(&mut host, "out"), "BODY,BODY,tall,tall");
    }
}

mod subgrid_and_orthogonal_writing_modes {
    use super::*;

    #[test]
    fn subgrid_implicit_track_bridging_positive_and_negative_lines() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #g1 {
                display: grid;
                grid-template-columns: [a] 60px [b] 60px [c];
                grid-auto-columns: 40px;
                column-gap: 10px;
                width: 300px;
            }
            #sg1 {
                grid-column: 2 / span 3;
                display: grid;
                grid-template-columns: subgrid;
            }
            #g2 {
                display: grid;
                grid-template-columns: [e1] 50px [e2] 50px [e3];
                grid-auto-columns: 30px;
                column-gap: 10px;
                width: 300px;
            }
            #sg2 {
                grid-column: -4 / span 3;
                display: grid;
                grid-template-columns: subgrid;
            }
            #named { grid-column: e1 / e2; }
            .box { height: 20px; }
        </style></head><body>
            <div id="g1">
                <div id="sg1">
                    <div id="i1" class="box"></div>
                    <div id="i2" class="box"></div>
                    <div id="i3" class="box"></div>
                </div>
            </div>
            <div id="g2">
                <div id="sg2">
                    <div id="neg" class="box" style="grid-column: 1;"></div>
                    <div id="named" class="box"></div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.left)}:${Math.round(b.width)}`;
                };
                document.getElementById("out").textContent = [
                    r("sg1"), r("i1"), r("i2"), r("i3"), r("sg2"), r("neg"), r("named")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // g1 tracks: 60 (0..60), 60 (70..130), 40 (140..180), 40 (190..230); sg1 spans 2..5 => 70..230 (w=160)
        // g2 shift=1: implicit 30 (0..30), e1..e2 50 (40..90), e2..e3 50 (100..150); sg2 spans 0..3 => 0..150
        assert_eq!(
            text_of(&mut host, "out"),
            "70:160,70:60,140:40,190:40,0:150,0:30,40:50"
        );
    }

    #[test]
    fn subgrid_indefinite_span_from_explicit_line_names() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #parent {
                display: grid;
                grid-template-columns: 50px 70px 90px;
                column-gap: 10px;
                width: 300px;
            }
            #sub {
                display: grid;
                grid-template-columns: subgrid [a] [b] [c];
            }
            #left { grid-column: a / b; height: 20px; }
            #right { grid-column: b / c; height: 20px; }
        </style></head><body>
            <div id="parent">
                <div id="sub">
                    <div id="left"></div>
                    <div id="right"></div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.left)}:${Math.round(b.width)}`;
                };
                document.getElementById("out").textContent = [r("sub"), r("left"), r("right")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // 3 explicit line names => span 2 => tracks 50 + 10 + 70 = 130
        assert_eq!(text_of(&mut host, "out"), "0:130,0:50,60:70");
    }

    #[test]
    fn subgrid_nested_three_level_intrinsic_track_sizing() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #root {
                display: grid;
                grid-template-columns: auto auto;
                column-gap: 10px;
                width: max-content;
            }
            #lvl1 {
                grid-column: 1 / span 2;
                display: grid;
                grid-template-columns: subgrid;
                margin: 0 4px;
                padding: 0 6px;
            }
            #lvl2 {
                grid-column: 1 / span 2;
                display: grid;
                grid-template-columns: subgrid;
                padding: 0 5px;
            }
            #leaf1 { width: 80px; height: 20px; }
            #leaf2 { width: 110px; height: 20px; }
        </style></head><body>
            <div id="root">
                <div id="lvl1">
                    <div id="lvl2">
                        <div id="leaf1"></div>
                        <div id="leaf2"></div>
                    </div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.left)}:${Math.round(b.width)}`;
                };
                document.getElementById("out").textContent = [
                    r("root"), r("lvl1"), r("lvl2"), r("leaf1"), r("leaf2")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // outer edges = 4+6+5 = 15 on each side; col0 = 15+80 = 95, col1 = 110+15 = 125; total = 95+10+125 = 230
        assert_eq!(
            text_of(&mut host, "out"),
            "0:230,4:222,10:210,15:80,105:110"
        );
    }

    #[test]
    fn subgrid_nested_gap_overrides_single_and_multi_level() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #root {
                display: grid;
                grid-template-columns: auto auto;
                column-gap: 10px;
                width: max-content;
            }
            #outer_sub {
                grid-column: 1 / span 2;
                grid-row: 1;
                display: grid;
                grid-template-columns: subgrid;
                column-gap: 30px;
            }
            #inner_sub {
                grid-column: 1 / span 2;
                display: grid;
                grid-template-columns: subgrid;
                column-gap: 0px;
            }
            #inherit_sub {
                grid-column: 1 / span 2;
                grid-row: 2;
                display: grid;
                grid-template-columns: subgrid;
                column-gap: normal;
            }
            .w60 { width: 60px; height: 20px; }
            .w40 { width: 40px; height: 20px; }
        </style></head><body>
            <div id="root">
                <div id="outer_sub">
                    <div id="inner_sub">
                        <div id="in1" class="w60"></div>
                        <div id="in2" class="w60"></div>
                    </div>
                </div>
                <div id="inherit_sub">
                    <div id="ih1" class="w40"></div>
                    <div id="ih2" class="w40"></div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.left)}:${Math.round(b.width)}`;
                };
                const gapIn = Math.round(
                    document.getElementById("in2").getBoundingClientRect().left
                    - document.getElementById("in1").getBoundingClientRect().right
                );
                const gapIh = Math.round(
                    document.getElementById("ih2").getBoundingClientRect().left
                    - document.getElementById("ih1").getBoundingClientRect().right
                );
                document.getElementById("out").textContent = [
                    r("root"), r("in1"), r("in2"), r("ih1"), r("ih2"), gapIn, gapIh
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // inner_sub gap=0 vs root gap=10 => half_diff=-5 on each internal edge
        // in1 contributes 60-5=55, in2 contributes 60-5=55 (total root = 55+10+55=120)
        // in1 gets [0..60], in2 gets [60..120] => gap=0; inherit_sub gets [0..55], [65..120] => gap=10
        assert_eq!(
            text_of(&mut host, "out"),
            "0:120,0:60,60:60,0:40,65:40,0,25"
        );
    }

    #[test]
    fn subgrid_row_only_containing_nested_col_subgrid_intrinsic_width() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #outer {
                display: grid;
                grid-template-columns: auto;
                grid-template-rows: auto auto;
                width: max-content;
            }
            #row_sub {
                grid-row: 1 / span 2;
                display: grid;
                grid-template-rows: subgrid;
                grid-template-columns: auto auto;
                column-gap: 10px;
            }
            #col_sub {
                grid-column: 1 / span 2;
                display: grid;
                grid-template-columns: subgrid;
            }
            #a { width: 70px; height: 24px; }
            #b { width: 90px; height: 24px; }
        </style></head><body>
            <div id="outer">
                <div id="row_sub">
                    <div id="col_sub">
                        <div id="a"></div>
                        <div id="b"></div>
                    </div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                const l = id => Math.round(document.getElementById(id).getBoundingClientRect().left);
                document.getElementById("out").textContent = [
                    w("outer"), w("row_sub"), l("a"), w("a"), l("b"), w("b")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "170,170,0,70,80,90");
    }

    #[test]
    fn subgrid_clamping_overflow_items_and_mixed_row_col_subgrids() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #parent {
                display: grid;
                grid-template-columns: 60px 80px;
                grid-template-rows: 30px 30px;
                gap: 10px;
                width: 200px;
            }
            #sub {
                grid-column: 1 / 3;
                grid-row: 1 / 3;
                display: grid;
                grid-template-columns: subgrid;
                grid-template-rows: subgrid;
            }
            #hi { grid-column: 6; grid-row: 1; }
            #lo { grid-column: -6; grid-row: 2; }
            #ov { grid-column: 1 / span 5; grid-row: 2; }
        </style></head><body>
            <div id="parent">
                <div id="sub">
                    <div id="hi"></div>
                    <div id="lo"></div>
                    <div id="ov"></div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.left)}:${Math.round(b.width)}:${Math.round(b.top)}`;
                };
                document.getElementById("out").textContent = [r("sub"), r("hi"), r("lo"), r("ov")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // hi clamps to track 1 (70..150, w=80), lo clamps to track 0 (0..60, w=60), ov clamps to 0..150 (w=150)
        assert_eq!(
            text_of(&mut host, "out"),
            "0:150:0,70:80:0,0:60:40,0:150:40"
        );
    }

    #[test]
    fn orthogonal_vertical_child_in_horizontal_row_flex_definite_and_auto_height() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            .flex { display: flex; width: 360px; font: 16px/20px sans-serif; }
            #short { height: 60px; }
            #tall { height: 240px; }
            .vert { writing-mode: vertical-rl; }
            .sib { width: 40px; height: 20px; flex: none; }
        </style></head><body>
            <div id="short" class="flex">
                <div id="v_short" class="vert">one two three four five six seven eight</div>
                <div id="s_short" class="sib"></div>
            </div>
            <div id="tall" class="flex">
                <div id="v_tall" class="vert">one two three four five six seven eight</div>
                <div id="s_tall" class="sib"></div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => document.getElementById(id).getBoundingClientRect();
                const vs = r("v_short"), ss = r("s_short"), vt = r("v_tall"), st = r("s_tall");
                document.getElementById("out").textContent = [
                    vs.width > vt.width,
                    vs.width >= 40,
                    Math.round(ss.left) >= Math.round(vs.right),
                    Math.round(st.left) >= Math.round(vt.right)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "true,true,true,true");
    }

    #[test]
    fn orthogonal_vertical_child_in_horizontal_column_flex_non_stretch() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #col {
                display: flex;
                flex-direction: column;
                align-items: flex-start;
                width: 300px;
                font: 16px/20px sans-serif;
            }
            #v_start { writing-mode: vertical-rl; height: 80px; }
            #v_stretch { writing-mode: vertical-rl; height: 80px; align-self: stretch; }
        </style></head><body>
            <div id="col">
                <div id="v_start">hello</div>
                <div id="v_stretch">hello</div>
            </div>
            <div id="out"></div>
            <script>
                const ws = Math.round(document.getElementById("v_start").getBoundingClientRect().width);
                const wt = Math.round(document.getElementById("v_stretch").getBoundingClientRect().width);
                document.getElementById("out").textContent = `${ws < 100},${wt}`;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "true,300");
    }

    #[test]
    fn orthogonal_vertical_child_in_horizontal_grid_definite_row_track() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            .grid {
                display: grid;
                grid-template-columns: auto 40px;
                width: 360px;
                font: 16px/20px sans-serif;
            }
            #g_short { grid-template-rows: 60px; }
            #g_tall { grid-template-rows: 240px; }
            .vert { writing-mode: vertical-rl; }
        </style></head><body>
            <div id="g_short" class="grid">
                <div id="v1" class="vert">alpha beta gamma delta epsilon zeta</div>
                <div id="b1"></div>
            </div>
            <div id="g_tall" class="grid">
                <div id="v2" class="vert">alpha beta gamma delta epsilon zeta</div>
                <div id="b2"></div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => document.getElementById(id).getBoundingClientRect();
                const v1 = r("v1"), b1 = r("b1"), v2 = r("v2"), b2 = r("b2");
                document.getElementById("out").textContent = [
                    v1.width > v2.width,
                    Math.round(b1.left) >= Math.round(v1.right),
                    Math.round(b2.left) >= Math.round(v2.right),
                    Math.round(v1.height) <= 60
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "true,true,true,true");
    }

    #[test]
    fn orthogonal_horizontal_child_in_vertical_flex_and_vertical_grid() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #vgrid {
                writing-mode: vertical-rl;
                display: grid;
                grid-template-rows: 90px;
                grid-template-columns: auto;
                height: 220px;
                font: 16px/20px sans-serif;
            }
            #h_in_vgrid { writing-mode: horizontal-tb; }
            #vflex {
                writing-mode: vertical-rl;
                display: flex;
                height: 180px;
                font: 16px/20px sans-serif;
            }
            #h_fixed { writing-mode: horizontal-tb; width: 80px; }
            #h_auto { writing-mode: horizontal-tb; }
        </style></head><body>
            <div id="vgrid">
                <div id="h_in_vgrid">one two three four five six seven eight</div>
            </div>
            <div id="vflex">
                <div id="h_fixed">one two three four five</div>
                <div id="h_auto">hi</div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => document.getElementById(id).getBoundingClientRect();
                const hg = r("h_in_vgrid"), hf = r("h_fixed"), ha = r("h_auto");
                document.getElementById("out").textContent = [
                    Math.round(hg.width),
                    hg.height >= 40,
                    Math.round(hf.width),
                    hf.height >= 40,
                    ha.width < 120
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "90,true,80,true,true");
    }
}

mod text_wrap_hyphens_and_anywhere {
    use super::*;
    use synth_ttf::build;

    fn mono_latin_ttf() -> Vec<u8> {
        let mut cmap = Vec::new();
        let mut glyphs = vec![(500_u16, None)];
        let chars: Vec<char> = (' '..='~').collect();
        for (idx, ch) in chars.into_iter().enumerate() {
            let gid = (idx + 1) as u16;
            cmap.push((ch as u16, gid));
            let rect = if ch == ' ' {
                None
            } else if ch == '-' {
                Some((50, 200, 450, 320))
            } else {
                Some((50, 0, 450, 600))
            };
            glyphs.push((500, rect));
        }
        build(&cmap, &glyphs, None, None, None)
    }

    #[test]
    fn css_supports_text_wrap_hyphens_and_overflow_wrap() {
        let html = r#"<!doctype html><html><head><style>
            #at { width: 10px; }
            @supports (text-wrap: balance) and (text-wrap: pretty) and (text-wrap-style: balance) and (hyphens: auto) and (overflow-wrap: anywhere) {
                #at { width: 77px; }
            }
        </style></head><body>
            <div id="at"></div>
            <div id="out"></div>
            <script>
                const s = (p, v) => CSS.supports(p, v);
                document.getElementById("out").textContent = [
                    s("text-wrap", "balance"),
                    s("text-wrap", "pretty"),
                    s("text-wrap", "wrap balance"),
                    s("text-wrap", "nowrap"),
                    s("text-wrap", "bogus"),
                    s("text-wrap-style", "balance"),
                    s("text-wrap-style", "pretty"),
                    s("text-wrap-style", "nowrap"),
                    s("text-wrap-mode", "wrap"),
                    s("hyphens", "none"),
                    s("hyphens", "manual"),
                    s("hyphens", "auto"),
                    s("-webkit-hyphens", "auto"),
                    s("hyphens", "bogus"),
                    s("overflow-wrap", "anywhere"),
                    s("overflow-wrap", "break-word"),
                    Math.round(document.getElementById("at").getBoundingClientRect().width)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "true,true,true,true,false,true,true,false,true,true,true,true,false,false,true,true,77"
        );
    }

    #[test]
    fn text_wrap_balance_equalizes_multiline_headline_widths_and_preserves_line_count() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptMono"; src: url(/fonts/mono.ttf); }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            .box { width: 185px; font: 20px/24px "WptMono"; }
            #auto { text-wrap: auto; }
            #bal { text-wrap: balance; text-align: center; }
            #reset { text-wrap: balance; white-space: normal; }
            span { color: #cc0000; }
        </style></head><body>
            <div id="auto" class="box">This is a <span>headline</span> title</div>
            <div id="bal" class="box">This is a <span>headline</span> title</div>
            <div id="reset" class="box">This is a <span>headline</span> title</div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/mono.ttf", mono_latin_ttf(), VIEWPORT);
        let _ = render_frame(&mut host);
        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let doc = host.browser().document().expect("doc");
        let doc = doc.borrow();

        let line_widths = |id: &str| -> Vec<f32> {
            let node = doc.find_element_by_id(id).expect(id);
            let mut rows: Vec<(f32, f32, f32)> = Vec::new();
            for (r, _) in layout.text_runs_in(node) {
                if let Some(row) = rows.iter_mut().find(|row| (row.0 - r.y).abs() < 1.0) {
                    row.1 = row.1.min(r.x);
                    row.2 = row.2.max(r.x + r.width);
                } else {
                    rows.push((r.y, r.x, r.x + r.width));
                }
            }
            rows.sort_by(|a, b| a.0.total_cmp(&b.0));
            rows.into_iter().map(|(_, l, r)| r - l).collect()
        };

        let auto_w = line_widths("auto");
        let bal_w = line_widths("bal");
        let reset_w = line_widths("reset");
        assert_eq!(auto_w.len(), 2, "greedy should be 2 lines: {auto_w:?}");
        assert_eq!(bal_w.len(), 2, "balanced keeps 2 lines: {bal_w:?}");
        let auto_spread = (auto_w[0] - auto_w[1]).abs();
        let bal_spread = (bal_w[0] - bal_w[1]).abs();
        assert!(
            bal_spread < auto_spread * 0.5,
            "balance should reduce width spread: auto={auto_w:?} ({auto_spread}) vs bal={bal_w:?} ({bal_spread})"
        );
        // white-space: normal resets text-wrap-style back to auto
        assert!(
            (reset_w[0] - auto_w[0]).abs() < 1.0 && (reset_w[1] - auto_w[1]).abs() < 1.0,
            "white-space shorthand should reset text-wrap-style: reset={reset_w:?} auto={auto_w:?}"
        );
    }

    #[test]
    fn text_wrap_pretty_avoids_single_word_orphan_without_adding_lines() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptMono"; src: url(/fonts/mono.ttf); }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            .box { width: 205px; font: 20px/24px "WptMono"; }
            #auto { text-wrap: auto; }
            #pretty { text-wrap: pretty; }
        </style></head><body>
            <div id="auto" class="box">The quick brown fox jumps over the lazy dog</div>
            <div id="pretty" class="box">The quick brown fox jumps over the lazy dog</div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/mono.ttf", mono_latin_ttf(), VIEWPORT);
        let _ = render_frame(&mut host);
        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let doc = host.browser().document().expect("doc");
        let doc = doc.borrow();

        let lines_of = |id: &str| -> Vec<String> {
            let node = doc.find_element_by_id(id).expect(id);
            let mut rows: Vec<(f32, String)> = Vec::new();
            for (r, text) in layout.text_runs_in(node) {
                if let Some(row) = rows.iter_mut().find(|row| (row.0 - r.y).abs() < 1.0) {
                    row.1.push_str(&text);
                } else {
                    rows.push((r.y, text));
                }
            }
            rows.sort_by(|a, b| a.0.total_cmp(&b.0));
            rows.into_iter()
                .map(|(_, s)| s.trim().to_string())
                .collect()
        };

        let auto_lines = lines_of("auto");
        let pretty_lines = lines_of("pretty");
        assert_eq!(auto_lines.len(), 3, "auto lines: {auto_lines:?}");
        assert_eq!(
            pretty_lines.len(),
            auto_lines.len(),
            "pretty keeps same line count: {pretty_lines:?}"
        );
        assert_eq!(auto_lines.last().unwrap().split_whitespace().count(), 1);
        assert!(
            pretty_lines.last().unwrap().split_whitespace().count() >= 2,
            "pretty should avoid 1-word orphan last line: {pretty_lines:?}"
        );
    }

    #[test]
    fn text_wrap_balance_respects_line_cap_and_forced_br_paragraphs() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptMono"; src: url(/fonts/mono.ttf); }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #brbox { width: 185px; font: 20px/24px "WptMono"; text-wrap: balance; }
            #longbox { width: 120px; font: 20px/24px "WptMono"; text-wrap: balance; }
        </style></head><body>
            <div id="brbox">This is a headline title<br>Another short heading line</div>
            <div id="longbox">one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen</div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/mono.ttf", mono_latin_ttf(), VIEWPORT);
        let _ = render_frame(&mut host);
        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let doc = host.browser().document().expect("doc");
        let doc = doc.borrow();

        let count_lines = |id: &str| -> Vec<(f32, f32)> {
            let node = doc.find_element_by_id(id).expect(id);
            let mut rows: Vec<(f32, f32, f32)> = Vec::new();
            for (r, _) in layout.text_runs_in(node) {
                if let Some(row) = rows.iter_mut().find(|row| (row.0 - r.y).abs() < 1.0) {
                    row.1 = row.1.min(r.x);
                    row.2 = row.2.max(r.x + r.width);
                } else {
                    rows.push((r.y, r.x, r.x + r.width));
                }
            }
            rows.sort_by(|a, b| a.0.total_cmp(&b.0));
            rows.into_iter().map(|(y, l, r)| (y, r - l)).collect()
        };

        let br_lines = count_lines("brbox");
        assert_eq!(
            br_lines.len(),
            4,
            "two balanced 2-line paragraphs across <br>: {br_lines:?}"
        );
        // optimal balanced split of the first headline is 90px / 140px
        assert!(
            (br_lines[0].1 - br_lines[1].1).abs() <= 55.0 && br_lines[0].1 < 120.0,
            "first paragraph balanced: {br_lines:?}"
        );
        assert!(
            (br_lines[2].1 - br_lines[3].1).abs() <= 20.0,
            "second paragraph balanced: {br_lines:?}"
        );

        let long_lines = count_lines("longbox");
        assert!(
            long_lines.len() > 6,
            "long paragraph above 6-line cap falls back cleanly: {}",
            long_lines.len()
        );
    }

    #[test]
    fn soft_hyphen_u00ad_hyphens_none_vs_manual_rendering_and_breaking() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptMono"; src: url(/fonts/mono.ttf); }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; font: 20px/24px "WptMono"; color: #000000; }
            .wide { display: inline-block; }
            #man { position: absolute; left: 10px; top: 40px; width: 70px; hyphens: manual; }
            #none { position: absolute; left: 120px; top: 40px; width: 70px; hyphens: none; }
        </style></head><body>
            <span id="plain" class="wide">international</span>
            <span id="soft" class="wide">in&shy;ter&shy;na&shy;tion&shy;al</span>
            <div id="man">in&shy;ter&shy;na&shy;tion&shy;al</div>
            <div id="none">in&shy;ter&shy;na&shy;tion&shy;al</div>
            <div id="out"></div>
            <script>
                const r = id => document.getElementById(id).getBoundingClientRect();
                document.getElementById("out").textContent = [
                    Math.round(r("plain").width),
                    Math.round(r("soft").width),
                    Math.round(r("man").height),
                    Math.round(r("none").height)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/mono.ttf", mono_latin_ttf(), VIEWPORT);
        let canvas = render_frame(&mut host);
        // 13 chars * 10px = 130px; soft hyphen is invisible unbroken; width 70 fits "inter-" (60px) on line 1
        assert_eq!(text_of(&mut host, "out"), "130,130,72,24");

        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let doc = host.browser().document().expect("doc");
        let doc = doc.borrow();
        let man_node = doc.find_element_by_id("man").expect("man");
        let none_node = doc.find_element_by_id("none").expect("none");
        let man_runs: Vec<String> = layout
            .text_runs_in(man_node)
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        let none_runs: Vec<String> = layout
            .text_runs_in(none_node)
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        assert_eq!(man_runs, vec!["inter-", "nation-", "al"]);
        assert_eq!(none_runs, vec!["international"]);
        // visible '-' at end of line 1 of #man: x = 10 + 5*10 + 2 = 62, y near baseline - 5
        let hyphen_dark = (44..64).any(|y| pixel_at(&canvas, 65, y)[0] < 40);
        assert!(hyphen_dark, "visible hyphen should paint at line break");
    }

    #[test]
    fn hyphens_auto_breaks_long_english_words_and_reduces_min_content() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptMono"; src: url(/fonts/mono.ttf); }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { font: 20px/24px "WptMono"; }
            #auto_box { width: 90px; hyphens: auto; }
            #man_box { width: 90px; hyphens: manual; }
            #min_auto { width: min-content; hyphens: auto; }
            #min_none { width: min-content; hyphens: none; }
        </style></head><body>
            <div id="auto_box">internationalization</div>
            <div id="man_box">internationalization</div>
            <div id="min_auto">documentation</div>
            <div id="min_none">documentation</div>
            <div id="out"></div>
            <script>
                const r = id => document.getElementById(id).getBoundingClientRect();
                document.getElementById("out").textContent = [
                    r("auto_box").height >= 48,
                    Math.round(r("man_box").height),
                    r("min_auto").width < r("min_none").width,
                    Math.round(r("min_none").width)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/mono.ttf", mono_latin_ttf(), VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "true,24,true,130");
    }

    #[test]
    fn overflow_wrap_anywhere_vs_break_word_min_content_sizing() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptMono"; src: url(/fonts/mono.ttf); }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { font: 20px/24px "WptMono"; }
            .mc { width: min-content; }
            #mc_norm { overflow-wrap: normal; }
            #mc_bw { overflow-wrap: break-word; }
            #mc_any { overflow-wrap: anywhere; }
            #fixed_bw { width: 60px; overflow-wrap: break-word; }
        </style></head><body>
            <div id="mc_norm" class="mc">supercalifragilistic</div>
            <div id="mc_bw" class="mc">supercalifragilistic</div>
            <div id="mc_any" class="mc">supercalifragilistic</div>
            <div id="fixed_bw">supercalifragilistic</div>
            <div id="out"></div>
            <script>
                const r = id => document.getElementById(id).getBoundingClientRect();
                document.getElementById("out").textContent = [
                    Math.round(r("mc_norm").width),
                    Math.round(r("mc_bw").width),
                    Math.round(r("mc_any").width),
                    r("fixed_bw").height >= 72
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/mono.ttf", mono_latin_ttf(), VIEWPORT);
        let _ = render_frame(&mut host);
        // 20 chars * 10px = 200px for normal and break-word, 10px for anywhere; fixed_bw wraps to 4 lines (96px)
        assert_eq!(text_of(&mut host, "out"), "200,200,10,true");
    }

    #[test]
    fn overflow_wrap_anywhere_keeps_combining_and_indic_grapheme_clusters_intact() {
        let ttf = build(
            &[
                (b'e' as u16, 1),
                (0x0301, 2),
                (0x0915, 3),
                (0x094D, 4),
                (0x0937, 5),
            ],
            &[
                (500, None),
                (600, Some((50, 0, 550, 500))),
                (0, Some((200, 550, 400, 700))),
                (600, Some((50, 0, 550, 500))),
                (300, Some((50, 0, 250, 200))),
                (600, Some((50, 0, 550, 500))),
            ],
            None,
            None,
            None,
        );
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptClust"; src: url(/fonts/clust.ttf); }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { font: 20px/24px "WptClust"; }
            #comb { width: 15px; overflow-wrap: anywhere; }
            #indic { width: 35px; overflow-wrap: anywhere; }
            #mc_indic { width: min-content; overflow-wrap: anywhere; }
        </style></head><body>
            <div id="comb">e&#x0301;e&#x0301;e&#x0301;</div>
            <div id="indic">&#x0915;&#x094D;&#x0937;&#x0915;&#x094D;&#x0937;</div>
            <div id="mc_indic">&#x0915;&#x094D;&#x0937;&#x0915;&#x094D;&#x0937;</div>
            <div id="out"></div>
            <script>
                document.getElementById("out").textContent = Math.round(
                    document.getElementById("mc_indic").getBoundingClientRect().width
                );
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/clust.ttf", ttf, VIEWPORT);
        let _ = render_frame(&mut host);
        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let doc = host.browser().document().expect("doc");
        let doc = doc.borrow();
        let runs_of = |id: &str| -> Vec<String> {
            let node = doc.find_element_by_id(id).expect(id);
            layout
                .text_runs_in(node)
                .into_iter()
                .map(|(_, t)| t)
                .collect()
        };
        assert_eq!(runs_of("comb"), vec!["e\u{0301}", "e\u{0301}", "e\u{0301}"]);
        assert_eq!(
            runs_of("indic"),
            vec!["\u{0915}\u{094D}\u{0937}", "\u{0915}\u{094D}\u{0937}"]
        );
        // min-content keeps full 3-char indic conjunct (600+300+600 = 1500 upm -> 30px at 20px font)
        assert_eq!(text_of(&mut host, "out"), "30");
    }
}

mod bidi_and_indic_caret_selection {
    use super::*;
    use synth_ttf::{anchor, build, cov_f1, gdef_classes, ot_layout, push_u16};

    type LigatureSet<'a> = (u16, &'a [(u16, &'a [u16])]);

    fn lig_sub_f1(sets: &[LigatureSet<'_>]) -> Vec<u8> {
        let firsts: Vec<u16> = sets.iter().map(|&(f, _)| f).collect();
        let cov = cov_f1(&firsts);
        let mut set_bytes = Vec::new();
        let mut set_offs = Vec::new();
        let mut rel = 6 + cov.len() + sets.len() * 2;
        for &(_, ligs) in sets {
            set_offs.push(rel as u16);
            let mut ls = Vec::new();
            push_u16(&mut ls, ligs.len() as u16);
            let mut lrel = 2 + ligs.len() * 2;
            let mut lbytes = Vec::new();
            for &(lig_gid, comps) in ligs {
                push_u16(&mut ls, lrel as u16);
                let mut lt = Vec::new();
                push_u16(&mut lt, lig_gid);
                push_u16(&mut lt, (comps.len() + 1) as u16);
                for &c in comps {
                    push_u16(&mut lt, c);
                }
                lrel += lt.len();
                lbytes.extend(lt);
            }
            ls.extend(lbytes);
            rel += ls.len();
            set_bytes.extend(ls);
        }
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_u16(&mut out, (6 + sets.len() * 2) as u16);
        push_u16(&mut out, sets.len() as u16);
        for off in set_offs {
            push_u16(&mut out, off);
        }
        out.extend(cov);
        out.extend(set_bytes);
        out
    }

    fn single_sub_f2(pairs: &[(u16, u16)]) -> Vec<u8> {
        let from: Vec<u16> = pairs.iter().map(|&(a, _)| a).collect();
        let cov = cov_f1(&from);
        let mut out = Vec::new();
        push_u16(&mut out, 2);
        push_u16(&mut out, (6 + pairs.len() * 2) as u16);
        push_u16(&mut out, pairs.len() as u16);
        for &(_, to) in pairs {
            push_u16(&mut out, to);
        }
        out.extend(cov);
        out
    }

    fn mark_to_base_f1(
        mark_gid: u16,
        base_gid: u16,
        mark_anchor: (i16, i16),
        base_anchor: (i16, i16),
    ) -> Vec<u8> {
        let mc = cov_f1(&[mark_gid]);
        let bc = cov_f1(&[base_gid]);
        let mut ma = Vec::new();
        push_u16(&mut ma, 1);
        push_u16(&mut ma, 0);
        push_u16(&mut ma, 6);
        ma.extend(anchor(mark_anchor.0, mark_anchor.1));
        let mut ba = Vec::new();
        push_u16(&mut ba, 1);
        push_u16(&mut ba, 4);
        ba.extend(anchor(base_anchor.0, base_anchor.1));
        let o1 = 12_u16;
        let o2 = o1 + mc.len() as u16;
        let o3 = o2 + bc.len() as u16;
        let o4 = o3 + ma.len() as u16;
        let mut out = Vec::new();
        push_u16(&mut out, 1);
        push_u16(&mut out, o1);
        push_u16(&mut out, o2);
        push_u16(&mut out, 1);
        push_u16(&mut out, o3);
        push_u16(&mut out, o4);
        out.extend(mc);
        out.extend(bc);
        out.extend(ma);
        out.extend(ba);
        out
    }

    fn bidi_hebrew_latin_ttf() -> Vec<u8> {
        // 1000 upm: every glyph adv 500 (so at 80px font each char is 40px wide)
        let mut cmap = Vec::new();
        let mut glyphs = vec![(500_u16, None)];
        let chars: Vec<char> = (' '..='~')
            .chain(['\u{05E9}', '\u{05DC}', '\u{05D5}', '\u{05DD}'])
            .collect();
        for (idx, ch) in chars.into_iter().enumerate() {
            let gid = (idx + 1) as u16;
            cmap.push((ch as u16, gid));
            let rect = if ch == ' ' {
                None
            } else {
                Some((50, 0, 450, 500))
            };
            glyphs.push((500, rect));
        }
        build(&cmap, &glyphs, None, None, None)
    }

    fn indic_conjunct_reph_matra_ttf() -> Vec<u8> {
        // at 100px font, ka(1) 600, ssa(2) 600, halant(3) 400, ra(4) 600, matra_i(5) 400,
        // ka_half(6) 400, kssa(7) 700, reph(8) 0: kssa 70px, ki 100px, rka 60px
        let gdef = gdef_classes(&[0, 1, 1, 3, 1, 1, 1, 2, 3]);
        let rphf = lig_sub_f1(&[(4, &[(8, &[3])])]);
        let half = lig_sub_f1(&[(1, &[(6, &[3])])]);
        let pres = lig_sub_f1(&[(6, &[(7, &[2])])]);
        let gsub = ot_layout(
            *b"dev2",
            &[
                (*b"rphf", vec![0]),
                (*b"half", vec![1]),
                (*b"pres", vec![2]),
            ],
            &[(4, 0, vec![rphf]), (4, 0, vec![half]), (4, 0, vec![pres])],
        );
        let abvm = mark_to_base_f1(8, 1, (100, 0), (300, 450));
        let gpos = ot_layout(*b"dev2", &[(*b"abvm", vec![0])], &[(4, 0, vec![abvm])]);
        build(
            &[
                (0x0915, 1),
                (0x0937, 2),
                (0x094D, 3),
                (0x0930, 4),
                (0x093F, 5),
            ],
            &[
                (500, None),
                (600, Some((100, 0, 500, 300))),
                (600, Some((100, 0, 500, 300))),
                (400, Some((0, 0, 200, 100))),
                (600, Some((100, 0, 500, 300))),
                (400, Some((0, 0, 300, 450))),
                (400, Some((0, 0, 350, 300))),
                (700, Some((50, 0, 650, 300))),
                (0, Some((0, 0, 200, 150))),
            ],
            Some(gdef),
            Some(gsub),
            Some(gpos),
        )
    }

    #[test]
    fn rtl_hebrew_prose_caret_hit_testing_and_selection_visual_rects() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBidi"; src: url(/fonts/bidi.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #p {
                position: absolute; left: 20px; top: 20px; width: 200px;
                direction: rtl;
                font: 80px/80px "WptBidi";
                color: #000000;
            }
            #p::selection { background: #ff0000; }
        </style></head><body>
            <p id="p">&#x05E9;&#x05DC;&#x05D5;&#x05DD;</p>
        </body></html>"#;

        let mut host =
            open_host_with_font(html, "/fonts/bidi.ttf", bidi_hebrew_latin_ttf(), VIEWPORT);
        let _ = render_frame(&mut host);
        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let text_node = {
            let doc = host.browser().document().expect("doc");
            let doc = doc.borrow();
            let p = doc.find_element_by_id("p").expect("p");
            doc.children(p)[0]
        };

        // 4 hebrew chars * 40px = 160px right-aligned inside [20..220] => run spans x=[60..220]
        // logical char 0 ('ש') is rightmost [180..220], char 3 ('ם') is leftmost [60..100]
        let (n0, off0, c0) = layout.caret_at_point(215.0, 50.0).expect("right edge hit");
        let (n1, off1, c1) = layout
            .caret_at_point(185.0, 50.0)
            .expect("left half of char 0");
        let (n2, off2, c2) = layout.caret_at_point(142.0, 50.0).expect("mid hit");
        let (n4, off4, c4) = layout.caret_at_point(65.0, 50.0).expect("left edge hit");
        assert_eq!((n0, off0), (text_node, 0));
        assert_eq!((n1, off1), (text_node, 1));
        assert_eq!((n2, off2), (text_node, 2));
        assert_eq!((n4, off4), (text_node, 4));
        assert!(
            c0.x > c1.x && c1.x > c2.x && c2.x > c4.x,
            "RTL carets move leftward: c0={} c1={} c2={} c4={}",
            c0.x,
            c1.x,
            c2.x,
            c4.x
        );

        // logical 0..2 ("של") must highlight right half [140..220], 2..4 ("ום") left half [60..140]
        let r02 = layout.prose_selection_rects(&[(text_node, 0, 2, false)]);
        let r24 = layout.prose_selection_rects(&[(text_node, 2, 4, false)]);
        assert_eq!(r02.len(), 1);
        assert_eq!(r24.len(), 1);
        assert!((r02[0].x - 140.0).abs() < 1.5 && (r02[0].width - 80.0).abs() < 1.5);
        assert!((r24[0].x - 60.0).abs() < 1.5 && (r24[0].width - 80.0).abs() < 1.5);

        // pointer drag from right edge (x=215 -> offset 0) to middle (x=142 -> offset 2) paints red on right half only
        host.input(InputEvent::PointerDown {
            x: 215.0,
            y: 50.0,
            button: PointerButton::Primary,
        })
        .unwrap();
        host.input(InputEvent::PointerMove { x: 142.0, y: 50.0 })
            .unwrap();
        host.input(InputEvent::PointerUp {
            x: 142.0,
            y: 50.0,
            button: PointerButton::Primary,
        })
        .unwrap();
        let canvas = render_frame(&mut host);
        // top strip of line (y=25) has selection background #ff0000 on right half (x=180), white on left half (x=100)
        assert_eq!(&pixel_at(&canvas, 180, 25)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 100, 25)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mixed_ltr_rtl_cross_inline_bidi_caret_and_selection_rects() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBidi"; src: url(/fonts/bidi.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #p {
                position: absolute; left: 20px; top: 20px; width: 360px;
                font: 40px/40px "WptBidi";
                color: #000000;
            }
            #p::selection, #rtl::selection { background: #00aa00; }
        </style></head><body>
            <p id="p">Hi <span id="rtl">&#x05E9;&#x05DC;&#x05D5;&#x05DD;</span> ok</p>
            <div id="out"></div>
        </body></html>"#;

        let mut host =
            open_host_with_font(html, "/fonts/bidi.ttf", bidi_hebrew_latin_ttf(), VIEWPORT);
        let _ = render_frame(&mut host);
        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let (t_hi, t_rtl, t_ok) = {
            let doc = host.browser().document().expect("doc");
            let doc = doc.borrow();
            let p = doc.find_element_by_id("p").expect("p");
            let kids = doc.children(p);
            let rtl_span = doc.find_element_by_id("rtl").expect("rtl");
            (kids[0], doc.children(rtl_span)[0], kids[2])
        };

        // at 40px font each char = 20px: first span at x=[20..80], rtl span at x=[80..160], tail at x=[160..220]
        assert_eq!(
            layout.prose_text_offset_at(25.0, 35.0, false),
            Some((t_hi, 0))
        );
        assert_eq!(
            layout.prose_text_offset_at(45.0, 35.0, false),
            Some((t_hi, 1))
        );
        // inside rtl span [80..160]: right edge x=156 -> offset 0, middle x=122 -> offset 2, left edge x=84 -> offset 4
        assert_eq!(
            layout.prose_text_offset_at(156.0, 35.0, false),
            Some((t_rtl, 0))
        );
        assert_eq!(
            layout.prose_text_offset_at(122.0, 35.0, false),
            Some((t_rtl, 2))
        );
        assert_eq!(
            layout.prose_text_offset_at(84.0, 35.0, false),
            Some((t_rtl, 4))
        );
        assert_eq!(
            layout.prose_text_offset_at(215.0, 35.0, false),
            Some((t_ok, 3))
        );

        // drag from 'i' (x=45 -> t_hi offset 1) to middle of rtl (x=122 -> t_rtl offset 2)
        host.input(InputEvent::PointerDown {
            x: 45.0,
            y: 35.0,
            button: PointerButton::Primary,
        })
        .unwrap();
        host.input(InputEvent::PointerMove { x: 122.0, y: 35.0 })
            .unwrap();
        host.input(InputEvent::PointerUp {
            x: 122.0,
            y: 35.0,
            button: PointerButton::Primary,
        })
        .unwrap();
        let canvas = render_frame(&mut host);
        // right half of rtl span [120..160] painted green, left half [80..120] stays white
        assert_eq!(&pixel_at(&canvas, 140, 23)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 95, 23)[..3], &[255, 255, 255]);
    }

    #[test]
    fn indic_devanagari_conjunct_reph_and_matra_cluster_hit_testing_and_selection() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptDevaHit"; src: url(/fonts/devahit.ttf); }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #d {
                position: absolute; left: 20px; top: 20px; width: 360px;
                font: 100px/100px "WptDevaHit";
                color: #000000;
            }
            #d::selection { background: #0000ff; }
        </style></head><body>
            <div id="d">&#x0915;&#x094D;&#x0937;&#x0915;&#x093F;&#x0930;&#x094D;&#x0915;</div>
        </body></html>"#;

        let mut host = open_host_with_font(
            html,
            "/fonts/devahit.ttf",
            indic_conjunct_reph_matra_ttf(),
            VIEWPORT,
        );
        let _ = render_frame(&mut host);
        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let text_node = {
            let doc = host.browser().document().expect("doc");
            let doc = doc.borrow();
            let d = doc.find_element_by_id("d").expect("d");
            doc.children(d)[0]
        };

        // cluster 0 ("क्ष", utf16 0..3): x=[20..90] (mid=55)
        // cluster 1 ("कि", utf16 3..5): x=[90..190] (mid=140)
        // cluster 2 ("र्क", utf16 5..8): x=[190..250] (mid=220)
        assert_eq!(
            layout.prose_text_offset_at(35.0, 60.0, false),
            Some((text_node, 0))
        );
        assert_eq!(
            layout.prose_text_offset_at(75.0, 60.0, false),
            Some((text_node, 3))
        );
        assert_eq!(
            layout.prose_text_offset_at(110.0, 60.0, false),
            Some((text_node, 3))
        );
        assert_eq!(
            layout.prose_text_offset_at(165.0, 60.0, false),
            Some((text_node, 5))
        );
        assert_eq!(
            layout.prose_text_offset_at(205.0, 60.0, false),
            Some((text_node, 5))
        );
        assert_eq!(
            layout.prose_text_offset_at(240.0, 60.0, false),
            Some((text_node, 8))
        );

        let r0 = layout.prose_selection_rects(&[(text_node, 0, 3, false)]);
        let r1 = layout.prose_selection_rects(&[(text_node, 3, 5, false)]);
        let r2 = layout.prose_selection_rects(&[(text_node, 5, 8, false)]);
        assert!((r0[0].x - 20.0).abs() < 1.5 && (r0[0].width - 70.0).abs() < 1.5);
        assert!((r1[0].x - 90.0).abs() < 1.5 && (r1[0].width - 100.0).abs() < 1.5);
        assert!((r2[0].x - 190.0).abs() < 1.5 && (r2[0].width - 60.0).abs() < 1.5);

        // drag across cluster 1 ("कि", x=100 -> offset 3 to x=180 -> offset 5) highlights [90..190] in blue
        host.input(InputEvent::PointerDown {
            x: 100.0,
            y: 60.0,
            button: PointerButton::Primary,
        })
        .unwrap();
        host.input(InputEvent::PointerMove { x: 180.0, y: 60.0 })
            .unwrap();
        host.input(InputEvent::PointerUp {
            x: 180.0,
            y: 60.0,
            button: PointerButton::Primary,
        })
        .unwrap();
        let canvas = render_frame(&mut host);
        assert_eq!(&pixel_at(&canvas, 140, 24)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 50, 24)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 220, 24)[..3], &[255, 255, 255]);
    }

    #[test]
    fn indic_devanagari_keyboard_caret_steps_by_whole_grapheme_clusters() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptDevaKey"; src: url(/fonts/devakey.ttf); }
            * { margin: 0; padding: 0; }
            #d {
                position: absolute; left: 20px; top: 20px; width: 360px;
                font: 100px/100px "WptDevaKey";
            }
        </style></head><body>
            <div id="d">&#x0915;&#x094D;&#x0937;&#x0915;&#x093F;&#x0930;&#x094D;&#x0915;</div>
            <div id="out" style="display:none"></div>
            <script>
                document.addEventListener("selectionchange", () => {
                    const s = window.getSelection().toString();
                    document.getElementById("out").textContent = `${s}|${s.length}`;
                });
            </script>
        </body></html>"#;

        let mut host = open_host_with_font(
            html,
            "/fonts/devakey.ttf",
            indic_conjunct_reph_matra_ttf(),
            VIEWPORT,
        );
        let _ = render_frame(&mut host);
        // click at start (offset 0)
        host.input(InputEvent::PointerDown {
            x: 25.0,
            y: 60.0,
            button: PointerButton::Primary,
        })
        .unwrap();
        host.input(InputEvent::PointerUp {
            x: 25.0,
            y: 60.0,
            button: PointerButton::Primary,
        })
        .unwrap();
        let shift = KeyModifiers {
            shift: true,
            ..Default::default()
        };
        // step 1: entire conjunct "क्ष" (0..3)
        host.input(InputEvent::KeyDownWithModifiers {
            key: "ArrowRight".to_string(),
            modifiers: shift,
        })
        .unwrap();
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "\u{0915}\u{094D}\u{0937}|3");

        // step 2: adds "कि" (0..5)
        host.input(InputEvent::KeyDownWithModifiers {
            key: "ArrowRight".to_string(),
            modifiers: shift,
        })
        .unwrap();
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "\u{0915}\u{094D}\u{0937}\u{0915}\u{093F}|5"
        );

        // step 3: adds "र्क" (0..8)
        host.input(InputEvent::KeyDownWithModifiers {
            key: "ArrowRight".to_string(),
            modifiers: shift,
        })
        .unwrap();
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "\u{0915}\u{094D}\u{0937}\u{0915}\u{093F}\u{0930}\u{094D}\u{0915}|8"
        );

        // step back 1: removes whole "र्क" (0..5)
        host.input(InputEvent::KeyDownWithModifiers {
            key: "ArrowLeft".to_string(),
            modifiers: shift,
        })
        .unwrap();
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "\u{0915}\u{094D}\u{0937}\u{0915}\u{093F}|5"
        );

        // step back 2: removes whole "कि" (0..3)
        host.input(InputEvent::KeyDownWithModifiers {
            key: "ArrowLeft".to_string(),
            modifiers: shift,
        })
        .unwrap();
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "\u{0915}\u{094D}\u{0937}|3");

        // step back 3: removes whole "क्ष" (empty)
        host.input(InputEvent::KeyDownWithModifiers {
            key: "ArrowLeft".to_string(),
            modifiers: shift,
        })
        .unwrap();
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "|0");
    }

    #[test]
    fn rtl_and_mixed_bidi_input_control_caret_hit_testing_and_selection_paint() {
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptBidiIn"; src: url(/fonts/bidiin.ttf); }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            input {
                position: absolute; left: 20px; width: 220px; height: 50px;
                border: none; padding: 0; background: #ffffff; color: #000000;
                font: 40px/40px "WptBidiIn";
            }
            #rtl_in { top: 20px; direction: rtl; }
            #rtl_in::selection { background: #ff0000; }
            #mix_in { top: 90px; direction: ltr; }
        </style></head><body>
            <input id="rtl_in" value="&#x05E9;&#x05DC;&#x05D5;&#x05DD;">
            <input id="mix_in" value="ab &#x05E9;&#x05DC;&#x05D5;&#x05DD; cd">
            <script>
                const el = document.getElementById("rtl_in");
                el.focus();
                el.setSelectionRange(0, 2);
            </script>
        </body></html>"#;

        let mut host =
            open_host_with_font(html, "/fonts/bidiin.ttf", bidi_hebrew_latin_ttf(), VIEWPORT);
        let canvas = render_frame(&mut host);
        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let (rtl_node, mix_node) = {
            let doc = host.browser().document().expect("doc");
            let doc = doc.borrow();
            (
                doc.find_element_by_id("rtl_in").expect("rtl_in"),
                doc.find_element_by_id("mix_in").expect("mix_in"),
            )
        };

        // rtl_in: right-aligned 4 chars * 20px = 80px in [20..240] => x=[160..240]
        let (n_r, off_r, c_r) = layout.caret_at_point(236.0, 40.0).expect("rtl right");
        let (n_m, off_m, c_m) = layout.caret_at_point(202.0, 40.0).expect("rtl mid");
        let (n_l, off_l, c_l) = layout.caret_at_point(164.0, 40.0).expect("rtl left");
        assert_eq!((n_r, off_r), (rtl_node, 0));
        assert_eq!((n_m, off_m), (rtl_node, 2));
        assert_eq!((n_l, off_l), (rtl_node, 4));
        assert!(c_r.x > c_m.x && c_m.x > c_l.x);

        // selection (0, 2) on rtl_in paints #ff0000 on right half [200..240], white on left half [160..200]
        let right_sel = (22..68).any(|y| pixel_at(&canvas, 220, y)[..3] == [255, 0, 0]);
        let left_sel = (22..68).any(|y| pixel_at(&canvas, 175, y)[..3] == [255, 0, 0]);
        assert!(
            right_sel,
            "RTL input selection 0..2 should highlight right half"
        );
        assert!(
            !left_sel,
            "RTL input selection 0..2 should leave left half unselected"
        );

        // mix_in at y=[90..140]: "ab " [20..80], rtl [80..160], " cd" [160..220]
        assert_eq!(
            layout.control_text_offset_at(25.0, 110.0),
            Some((mix_node, 0))
        );
        assert_eq!(
            layout.control_text_offset_at(155.0, 110.0),
            Some((mix_node, 3))
        );
        assert_eq!(
            layout.control_text_offset_at(122.0, 110.0),
            Some((mix_node, 5))
        );
        assert_eq!(
            layout.control_text_offset_at(85.0, 110.0),
            Some((mix_node, 7))
        );
        assert_eq!(
            layout.control_text_offset_at(215.0, 110.0),
            Some((mix_node, 10))
        );
    }

    #[test]
    fn arabic_joining_rtl_prose_caret_and_selection_preserves_shaping() {
        // arabic beh (0x0628): isolated gid 1 (adv 1000), init gid 2 (adv 400), medi gid 3 (adv 300), fina gid 4 (adv 600)
        // at 100px font, three behs shape to [init(40px), medi(30px), fina(60px)] = 130px total (vs 300px unshaped)
        let init_sub = single_sub_f2(&[(1, 2)]);
        let medi_sub = single_sub_f2(&[(1, 3)]);
        let fina_sub = single_sub_f2(&[(1, 4)]);
        let gsub = ot_layout(
            *b"arab",
            &[
                (*b"init", vec![0]),
                (*b"medi", vec![1]),
                (*b"fina", vec![2]),
            ],
            &[
                (1, 0, vec![init_sub]),
                (1, 0, vec![medi_sub]),
                (1, 0, vec![fina_sub]),
            ],
        );
        let ttf = build(
            &[(0x0628, 1)],
            &[
                (500, None),
                (1000, Some((50, 0, 950, 400))),
                (400, Some((20, 0, 380, 400))),
                (300, Some((20, 0, 280, 400))),
                (600, Some((20, 0, 580, 400))),
            ],
            None,
            Some(gsub),
            None,
        );
        let html = r#"<!doctype html><html><head><style>
            @font-face { font-family: "WptArab"; src: url(/fonts/arab.ttf); }
            * { margin: 0; padding: 0; }
            #a {
                position: absolute; left: 20px; top: 20px; width: 200px;
                direction: rtl;
                font: 100px/100px "WptArab";
            }
        </style></head><body>
            <div id="a">&#x0628;&#x0628;&#x0628;</div>
        </body></html>"#;

        let mut host = open_host_with_font(html, "/fonts/arab.ttf", ttf, VIEWPORT);
        let _ = render_frame(&mut host);
        let layout = host.browser().layout(VIEWPORT).expect("layout");
        let text_node = {
            let doc = host.browser().document().expect("doc");
            let doc = doc.borrow();
            let a = doc.find_element_by_id("a").expect("a");
            doc.children(a)[0]
        };

        // right-aligned 130px run inside [20..220] => x=[90..220]
        // rtl visual spans: char 0 (init, 40px) [180..220], char 1 (medi, 30px) [150..180], char 2 (fina, 60px) [90..150]
        let r0 = layout.prose_selection_rects(&[(text_node, 0, 1, false)]);
        let r1 = layout.prose_selection_rects(&[(text_node, 1, 2, false)]);
        let r2 = layout.prose_selection_rects(&[(text_node, 2, 3, false)]);
        assert!(
            (r0[0].x - 180.0).abs() < 1.5 && (r0[0].width - 40.0).abs() < 1.5,
            "init form rect: {:?}",
            r0[0]
        );
        assert!(
            (r1[0].x - 150.0).abs() < 1.5 && (r1[0].width - 30.0).abs() < 1.5,
            "medi form rect: {:?}",
            r1[0]
        );
        assert!(
            (r2[0].x - 90.0).abs() < 1.5 && (r2[0].width - 60.0).abs() < 1.5,
            "fina form rect: {:?}",
            r2[0]
        );
        assert_eq!(
            layout.prose_text_offset_at(210.0, 60.0, false),
            Some((text_node, 0))
        );
        assert_eq!(
            layout.prose_text_offset_at(170.0, 60.0, false),
            Some((text_node, 1))
        );
        assert_eq!(
            layout.prose_text_offset_at(140.0, 60.0, false),
            Some((text_node, 2))
        );
        assert_eq!(
            layout.prose_text_offset_at(100.0, 60.0, false),
            Some((text_node, 3))
        );
    }
}

mod at_property_and_custom_animations {
    use super::*;

    #[test]
    fn at_property_syntax_types_initial_values_and_inheritance() {
        let html = r#"<!doctype html><html><head><style>
            @property --len-noinh { syntax: "<length>"; inherits: false; initial-value: 40px; }
            @property --len-inh { syntax: "<length>"; inherits: true; initial-value: 20px; }
            @property --num-p { syntax: "<number>"; inherits: false; initial-value: 0.5; }
            @property --pct-p { syntax: "<percentage>"; inherits: false; initial-value: 25%; }
            @property --col-p { syntax: "<color>"; inherits: false; initial-value: #00aa00; }
            @property --ang-p { syntax: "<angle>"; inherits: false; initial-value: 90deg; }
            @property --int-p { syntax: "<integer>"; inherits: false; initial-value: 3; }
            @property --lp-p { syntax: "<length-percentage>"; inherits: false; initial-value: 50%; }
            @property --star-p { syntax: "*"; inherits: false; initial-value: 60px; }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #parent {
                font-size: 20px;
                --len-noinh: 120px;
                --len-inh: 3em;
                --col-p: #ff0000;
            }
            #child {
                font-size: 10px;
                width: var(--len-noinh);
                height: var(--len-inh);
                background: var(--col-p);
            }
            #types {
                width: 200px;
                height: 20px;
            }
            #t-pct { width: var(--pct-p); height: 10px; }
            #t-lp { width: var(--lp-p); height: 10px; }
            #t-int { width: calc(var(--int-p) * 20px); height: 10px; }
            #t-star { width: var(--star-p); height: 10px; }
            #t-num { opacity: var(--num-p); width: 20px; height: 20px; background: #0000ff; }
            #t-ang {
                width: 40px; height: 20px;
                background: linear-gradient(var(--ang-p), #ff0000 0%, #ff0000 49%, #0000ff 51%, #0000ff 100%);
            }
        </style></head><body>
            <div id="parent"><div id="child"></div></div>
            <div id="types">
                <div id="t-pct"></div>
                <div id="t-lp"></div>
                <div id="t-int"></div>
                <div id="t-star"></div>
                <div id="t-num"></div>
                <div id="t-ang"></div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return Math.round(b.width) + "x" + Math.round(b.height);
                };
                document.getElementById("out").textContent = [
                    r("child"), r("t-pct"), r("t-lp"), r("t-int"), r("t-star")
                ].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // inherits:false resets to 40px, inherits:true passes parent's computed 3em (60px) not child's 30px
        assert_eq!(text_of(&mut host, "out"), "40x60|50x10|100x10|60x10|60x10");
        // child gets non-inherited green initial-value, not parent's red
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[0, 170, 0]);
        // 90deg linear-gradient is left-to-right: red on left, blue on right
        let ang_y = 60 + 10 + 10 + 10 + 10 + 20 + 10;
        assert_eq!(&pixel_at(&canvas, 5, ang_y)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 35, ang_y)[..3], &[0, 0, 255]);
    }

    #[test]
    fn at_property_validation_rejects_invalid_and_non_independent_initial_values() {
        let html = r#"<!doctype html><html><head><style>
            @property --no-init { syntax: "<length>"; inherits: false; }
            @property --dep-em { syntax: "<length>"; inherits: false; initial-value: 2em; }
            @property --dep-var { syntax: "<length>"; inherits: false; initial-value: var(--ok); }
            @property --bad-syntax { syntax: "<not-a-type>"; inherits: false; initial-value: 10px; }
            @property --bad-inh { syntax: "<length>"; inherits: maybe; initial-value: 10px; }
            @property not-custom { syntax: "<length>"; inherits: false; initial-value: 10px; }
            @property --star-noinit { syntax: "*"; inherits: false; }
            * { margin: 0; padding: 0; }
            #parent {
                --no-init: 75px;
                --dep-em: 85px;
                --dep-var: 95px;
                --bad-syntax: 105px;
                --bad-inh: 115px;
                --star-noinit: 125px;
            }
            #a { width: var(--no-init, 10px); height: 10px; }
            #b { width: var(--dep-em, 10px); height: 10px; }
            #c { width: var(--dep-var, 10px); height: 10px; }
            #d { width: var(--bad-syntax, 10px); height: 10px; }
            #e { width: var(--bad-inh, 10px); height: 10px; }
            #f { width: var(--star-noinit, 33px); height: 10px; }
        </style></head><body>
            <div id="parent">
                <div id="a"></div>
                <div id="b"></div>
                <div id="c"></div>
                <div id="d"></div>
                <div id="e"></div>
                <div id="f"></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent =
                    ["a", "b", "c", "d", "e", "f"].map(w).join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // invalid @property rules stay unregistered and inherit from #parent; valid * without initial-value uses var() fallback
        assert_eq!(text_of(&mut host, "out"), "75,85,95,105,115,33");
    }

    #[test]
    fn at_property_iacvt_fallback_for_inherited_and_non_inherited() {
        let html = r#"<!doctype html><html><head><style>
            @property --w-inh { syntax: "<length>"; inherits: true; initial-value: 30px; }
            @property --w-noinh { syntax: "<length>"; inherits: false; initial-value: 45px; }
            @property --col-noinh { syntax: "<color>"; inherits: false; initial-value: #00aa00; }
            @property --n-int { syntax: "<integer>"; inherits: false; initial-value: 4; }
            * { margin: 0; padding: 0; }
            #parent {
                --w-inh: 110px;
                --w-noinh: 140px;
            }
            #c1 {
                --w-inh: not-a-length;
                --w-noinh: red;
                --col-noinh: 99px;
                --n-int: 1.5;
                width: var(--w-inh, 999px);
                height: var(--w-noinh, 999px);
                background: var(--col-noinh, #ff0000);
            }
            #c2 {
                --n-int: 2.5;
                width: calc(var(--n-int) * 10px);
                height: 10px;
            }
        </style></head><body>
            <div id="parent">
                <div id="c1"></div>
                <div id="c2"></div>
            </div>
            <div id="out"></div>
            <script>
                const b1 = document.getElementById("c1").getBoundingClientRect();
                const b2 = document.getElementById("c2").getBoundingClientRect();
                document.getElementById("out").textContent = [
                    Math.round(b1.width), Math.round(b1.height), Math.round(b2.width)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // iacvt falls back to inherited 110px for inherits:true and initial-value 45px / 40px for inherits:false
        assert_eq!(text_of(&mut host, "out"), "110,45,40");
        // invalid color 99px falls back to registered green initial-value, not var() red fallback
        assert_eq!(&pixel_at(&canvas, 20, 20)[..3], &[0, 170, 0]);
    }

    #[test]
    fn at_property_alternation_and_list_multipliers() {
        let html = r#"<!doctype html><html><head><style>
            @property --choice { syntax: "<length> | <percentage>"; inherits: false; initial-value: 20px; }
            @property --kw { syntax: "auto | <length>"; inherits: false; initial-value: auto; }
            @property --pad-list { syntax: "<length>+"; inherits: false; initial-value: 10px; }
            @property --cols { syntax: "<color>#"; inherits: false; initial-value: #ff0000, #0000ff; }
            * { margin: 0; padding: 0; }
            #wrap { width: 200px; }
            #a { --choice: 40%; width: var(--choice); height: 10px; }
            #b { --choice: 55px; width: var(--choice); height: 10px; }
            #c { --choice: blue; width: var(--choice); height: 10px; }
            #d { --kw: 70px; width: var(--kw); height: 10px; }
            #e { --kw: bogus; width: var(--kw); height: 10px; }
            #f { --pad-list: 5px 15px; padding: var(--pad-list); width: 20px; height: 10px; }
            #g { --pad-list: 5px red; padding: var(--pad-list); width: 20px; height: 10px; }
            #h {
                --cols: #00aa00, #0000ff;
                width: 40px; height: 20px;
                background: linear-gradient(90deg, var(--cols));
            }
        </style></head><body>
            <div id="wrap">
                <div id="a"></div>
                <div id="b"></div>
                <div id="c"></div>
                <div id="d"></div>
                <div id="e"></div>
                <div id="f"></div>
                <div id="g"></div>
                <div id="h"></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent =
                    ["a", "b", "c", "d", "e", "f", "g"].map(w).join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // f has 20 + 2*15 = 50px border-box width; g rejects invalid list token and falls back to 20 + 2*10 = 40px
        assert_eq!(text_of(&mut host, "out"), "80,55,20,70,200,50,40");
        // #h starts at y = 5*10 + 20 + 30 = 100
        let h_left = pixel_at(&canvas, 2, 110);
        let h_right = pixel_at(&canvas, 38, 110);
        assert!(
            h_left[1] > 140 && h_left[0] < 30,
            "left stop green: {h_left:?}"
        );
        assert!(
            h_right[2] > 200 && h_right[1] < 30,
            "right stop blue: {h_right:?}"
        );
    }

    #[test]
    fn register_property_api_duplicates_and_override_precedence() {
        let html = r#"<!doctype html><html><head><style>
            @property --shared { syntax: "<length>"; inherits: false; initial-value: 30px; }
            * { margin: 0; padding: 0; }
            #a { width: var(--js-w); height: 10px; }
            #b { width: var(--shared); height: 10px; }
        </style></head><body>
            <div id="a"></div>
            <div id="b"></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                    document.getElementById("out").textContent = w("a") + "," + w("b");
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        {
            let doc = host.browser().document().expect("document");
            let mut doc = doc.borrow_mut();
            assert!(
                doc.register_property("no-dashes", "<length>", false, Some("10px"))
                    .is_err()
            );
            assert!(
                doc.register_property("--bad-syn", "<bogus>", false, Some("10px"))
                    .is_err()
            );
            assert!(
                doc.register_property("--no-init", "<length>", false, None)
                    .is_err()
            );
            assert!(
                doc.register_property("--dep-init", "<length>", false, Some("2em"))
                    .is_err()
            );
            assert!(
                doc.register_property("--js-w", "<length>", false, Some("85px"))
                    .is_ok()
            );
            assert!(
                doc.register_property("--js-w", "<length>", false, Some("99px"))
                    .is_err()
            );
            // programmatic registration overrides @property for the same name
            assert!(
                doc.register_property("--shared", "<length>", false, Some("135px"))
                    .is_ok()
            );
        }
        let _ = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "85,135");

        let mut sheet = Stylesheet::parse("").expect("sheet");
        assert!(
            sheet
                .register_property("--s", "<number>", true, Some("2"))
                .is_ok()
        );
        assert!(
            sheet
                .register_property("--s", "<number>", true, Some("3"))
                .is_err()
        );
    }

    #[test]
    fn at_property_keyframes_smooth_length_color_number_angle_integer() {
        let html = r#"<!doctype html><html><head><style>
            @property --w { syntax: "<length>"; inherits: false; initial-value: 40px; }
            @property --bg { syntax: "<color>"; inherits: false; initial-value: #ff0000; }
            @property --n { syntax: "<number>"; inherits: false; initial-value: 1; }
            @property --int { syntax: "<integer>"; inherits: false; initial-value: 2; }
            @property --ang { syntax: "<angle>"; inherits: false; initial-value: 0deg; }
            @keyframes anim {
                from { --w: 40px; --bg: #ff0000; --n: 2; --int: 2; --ang: 0deg; }
                to { --w: 160px; --bg: #0000ff; --n: 6; --int: 8; --ang: 180deg; }
            }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #box {
                width: var(--w);
                height: calc(var(--int) * 10px);
                background: var(--bg);
                animation: anim 1000ms linear forwards;
            }
            #num-box {
                width: calc(var(--n) * 20px);
                height: 20px;
                background: #00aa00;
                animation: anim 1000ms linear forwards;
            }
            #ang-box {
                width: 60px;
                height: 60px;
                background: linear-gradient(var(--ang), #ff0000 0%, #ff0000 45%, #0000ff 55%, #0000ff 100%);
                animation: anim 1000ms linear forwards;
            }
        </style></head><body>
            <div id="box"></div>
            <div id="num-box"></div>
            <div id="ang-box"></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    const b = document.getElementById("box").getBoundingClientRect();
                    const n = document.getElementById("num-box").getBoundingClientRect();
                    document.getElementById("out").textContent =
                        [b.width, b.height, n.width].map(Math.round).join(",");
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        host.input(InputEvent::AdvanceTime(500)).unwrap();
        let canvas = render_frame(&mut host);
        snap(&mut host);
        // at t=500ms: --w=100px, --int=5 (50px), --n=4 (80px), --bg=(128,0,128), --ang=90deg (left red, right blue)
        assert_eq!(text_of(&mut host, "out"), "100,50,80");
        let px = pixel_at(&canvas, 20, 20);
        assert!(
            (px[0] as i32 - 128).abs() <= 4 && px[1] <= 4 && (px[2] as i32 - 128).abs() <= 4,
            "interpolated purple: {px:?}"
        );
        let ang_left = pixel_at(&canvas, 10, 100);
        let ang_right = pixel_at(&canvas, 50, 100);
        assert!(
            ang_left[0] > 220 && ang_left[2] < 30,
            "90deg left red: {ang_left:?}"
        );
        assert!(
            ang_right[2] > 220 && ang_right[0] < 30,
            "90deg right blue: {ang_right:?}"
        );
    }

    #[test]
    fn at_property_unregistered_and_universal_flip_discretely() {
        let html = r#"<!doctype html><html><head><style>
            @property --reg { syntax: "<length>"; inherits: false; initial-value: 40px; }
            @property --star { syntax: "*"; inherits: false; initial-value: 40px; }
            @keyframes grow {
                from { --reg: 40px; --star: 40px; --unreg: 40px; }
                to { --reg: 140px; --star: 140px; --unreg: 140px; }
            }
            * { margin: 0; padding: 0; }
            .bar { height: 10px; animation: grow 1000ms linear forwards; }
            #reg { width: var(--reg); }
            #star { width: var(--star); }
            #unreg { width: var(--unreg); }
        </style></head><body>
            <div id="reg" class="bar"></div>
            <div id="star" class="bar"></div>
            <div id="unreg" class="bar"></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                    document.getElementById("out").textContent = [w("reg"), w("star"), w("unreg")].join(",");
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        host.input(InputEvent::AdvanceTime(250)).unwrap();
        let _ = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "65,40,40");

        host.input(InputEvent::AdvanceTime(500)).unwrap();
        let _ = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "115,140,140");
    }

    #[test]
    fn at_property_transition_on_custom_property() {
        let html = r#"<!doctype html><html><head><style>
            @property --box-w { syntax: "<length>"; inherits: false; initial-value: 40px; }
            @property --box-bg { syntax: "<color>"; inherits: false; initial-value: #ff0000; }
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #box {
                --box-w: 40px;
                --box-bg: #ff0000;
                width: var(--box-w);
                height: 40px;
                background: var(--box-bg);
                transition: --box-w 1000ms linear, --box-bg 1000ms linear;
            }
            #box.wide {
                --box-w: 140px;
                --box-bg: #0000ff;
            }
        </style></head><body>
            <div id="box"></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    document.getElementById("out").textContent =
                        String(Math.round(document.getElementById("box").getBoundingClientRect().width));
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        set_attr(&mut host, "box", "class", "wide");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        let _ = render_frame(&mut host);
        host.input(InputEvent::AdvanceTime(500)).unwrap();
        let canvas = render_frame(&mut host);
        snap(&mut host);
        let w = parse_f32_text(&mut host, "out");
        assert!((w - 90.0).abs() <= 2.0, "midpoint width: {w}");
        let px = pixel_at(&canvas, 20, 20);
        assert!(
            (px[0] as i32 - 128).abs() <= 5 && px[1] <= 4 && (px[2] as i32 - 128).abs() <= 5,
            "midpoint color: {px:?}"
        );
    }

    #[test]
    fn at_property_inherited_animated_custom_property_propagates_to_child() {
        let html = r#"<!doctype html><html><head><style>
            @property --theme-w { syntax: "<length>"; inherits: true; initial-value: 20px; }
            @keyframes grow-theme {
                from { --theme-w: 20px; }
                to { --theme-w: 180px; }
            }
            * { margin: 0; padding: 0; }
            #parent { animation: grow-theme 1000ms linear forwards; }
            #child { width: var(--theme-w); height: 20px; }
        </style></head><body>
            <div id="parent"><div id="child"></div></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    document.getElementById("out").textContent =
                        String(Math.round(document.getElementById("child").getBoundingClientRect().width));
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        host.input(InputEvent::AdvanceTime(500)).unwrap();
        let _ = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "100");
    }
}

mod scroll_driven_animations {
    use super::*;

    #[test]
    fn scroll_function_root_nearest_and_self_timelines() {
        let html = r#"<!doctype html><html><head><style>
            @keyframes grow { from { width: 20px; } to { width: 220px; } }
            @keyframes fade { from { background-color: #ff0000; } to { background-color: #0000ff; } }
            * { margin: 0; padding: 0; }
            body { height: 700px; background: #ffffff; }
            #root-bar {
                position: fixed; left: 0; top: 0; height: 20px;
                background: #00aa00;
                animation: grow linear both;
                animation-timeline: scroll(root);
            }
            #scroller {
                position: fixed; left: 0; top: 40px; width: 250px; height: 100px;
                overflow-y: auto;
                animation: fade linear both;
                animation-timeline: scroll(self);
            }
            #near-bar {
                height: 20px;
                background: #000000;
                animation: grow linear both;
                animation-timeline: scroll(nearest);
            }
            #spacer { height: 280px; }
        </style></head><body>
            <div id="root-bar"></div>
            <div id="scroller">
                <div id="near-bar"></div>
                <div id="spacer"></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                const sc = document.getElementById("scroller");
                const r0 = w("root-bar") + "," + w("near-bar");
                window.scrollTo(0, 200);
                sc.scrollTop = 100;
                const r1 = w("root-bar") + "," + w("near-bar");
                window.scrollTo(0, 400);
                sc.scrollTop = 200;
                const r2 = w("root-bar") + "," + w("near-bar");
                sc.scrollTop = 100;
                document.getElementById("out").textContent = r0 + "|" + r1 + "|" + r2;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // root max scroll = 700-300 = 400; scroller max scroll = 300-100 = 200
        assert_eq!(text_of(&mut host, "out"), "20,20|120,120|220,220");
        // scroller left at scrollTop=100 (50%): scroll(self) blends red->blue to purple
        let px = pixel_at(&canvas, 10, 80);
        assert!(
            (px[0] as i32 - 128).abs() <= 4 && px[1] <= 4 && (px[2] as i32 - 128).abs() <= 4,
            "scroll(self) midpoint purple: {px:?}"
        );
    }

    #[test]
    fn scroll_function_inline_and_x_axis_horizontal_scrolling() {
        let html = r#"<!doctype html><html><head><style>
            @keyframes grow { from { width: 10px; } to { width: 110px; } }
            * { margin: 0; padding: 0; }
            #hscroll { width: 100px; height: 60px; overflow-x: auto; overflow-y: hidden; }
            #track { width: 300px; height: 40px; }
            #a { height: 15px; animation: grow linear both; animation-timeline: scroll(inline); }
            #b { height: 15px; animation: grow linear both; animation-timeline: scroll(x); }
        </style></head><body>
            <div id="hscroll">
                <div id="track">
                    <div id="a"></div>
                    <div id="b"></div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const sc = document.getElementById("hscroll");
                const snap = () =>
                    Math.round(document.getElementById("a").getBoundingClientRect().width) + "," +
                    Math.round(document.getElementById("b").getBoundingClientRect().width);
                const s0 = snap();
                sc.scrollLeft = 100;
                const s1 = snap();
                sc.scrollLeft = 200;
                const s2 = snap();
                document.getElementById("out").textContent = s0 + "|" + s1 + "|" + s2;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "10,10|60,60|110,110");
    }

    #[test]
    fn named_scroll_timeline_ancestor_and_root_element() {
        let html = r#"<!doctype html><html><head><style>
            @keyframes grow { from { width: 20px; } to { width: 120px; } }
            * { margin: 0; padding: 0; }
            :root { scroll-timeline: --page block; }
            body { height: 700px; }
            #page-bar {
                position: fixed; left: 0; top: 0; height: 15px;
                animation: grow linear both;
                animation-timeline: --page;
            }
            #box {
                width: 200px; height: 100px; overflow-y: auto;
                scroll-timeline-name: --box-tl;
                scroll-timeline-axis: y;
            }
            #box-bar {
                height: 20px;
                animation: grow linear both;
                animation-timeline: --box-tl;
            }
            #inner { height: 280px; }
        </style></head><body>
            <div id="page-bar"></div>
            <div id="box">
                <div id="box-bar"></div>
                <div id="inner"></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                window.scrollTo(0, 200);
                document.getElementById("box").scrollTop = 50;
                document.getElementById("out").textContent = w("page-bar") + "," + w("box-bar");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // page 200/400 = 50% -> 70px; box 50/200 = 25% -> 45px
        assert_eq!(text_of(&mut host, "out"), "70,45");
    }

    #[test]
    fn named_scroll_timeline_preceding_sibling_and_timeline_scope() {
        let html = r#"<!doctype html><html><head><style>
            @keyframes grow { from { width: 20px; } to { width: 220px; } }
            * { margin: 0; padding: 0; }
            #scope { timeline-scope: --scoped; }
            #sib-sc {
                width: 150px; height: 100px; overflow-y: auto;
                scroll-timeline: --sib block;
            }
            #sib-inner { height: 300px; }
            #sib-target {
                height: 15px;
                animation: grow linear both;
                animation-timeline: --sib;
            }
            #scoped-wrap #scoped-sc {
                width: 150px; height: 100px; overflow-y: auto;
                scroll-timeline: --scoped block;
            }
            #scoped-inner { height: 300px; }
            #scoped-target {
                height: 15px;
                animation: grow linear both;
                animation-timeline: --scoped;
            }
        </style></head><body>
            <div id="sib-sc"><div id="sib-inner"></div></div>
            <div id="sib-target"></div>
            <div id="scope">
                <div id="scoped-target"></div>
                <div id="scoped-wrap">
                    <div id="scoped-sc"><div id="scoped-inner"></div></div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                document.getElementById("sib-sc").scrollTop = 100;
                document.getElementById("scoped-sc").scrollTop = 150;
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = w("sib-target") + "," + w("scoped-target");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // sib 100/200 = 50% -> 120px; scoped 150/200 = 75% -> 170px
        assert_eq!(text_of(&mut host, "out"), "120,170");
    }

    #[test]
    fn view_timeline_cover_contain_entry_exit_ranges() {
        // scrollport H=200, subject h=100 at s=300 inside 1000px content
        // cover [100..400], contain [200..300], entry [100..200], exit [300..400]
        let html = r#"<!doctype html><html><head><style>
            @keyframes grow { from { width: 100px; } to { width: 200px; } }
            * { margin: 0; padding: 0; }
            #sc { width: 300px; height: 200px; overflow-y: auto; }
            #top { height: 300px; }
            #subject { height: 100px; view-timeline: --v block; }
            #bot { height: 600px; }
            .bar { height: 10px; animation: grow linear both; animation-timeline: --v; }
            #r-cover { animation-range: cover; }
            #r-contain { animation-range: contain; }
            #r-entry { animation-range: entry; }
            #r-exit { animation-range: exit; }
        </style></head><body>
            <div id="sc">
                <div id="top"></div>
                <div id="subject">
                    <div id="r-cover" class="bar"></div>
                    <div id="r-contain" class="bar"></div>
                    <div id="r-entry" class="bar"></div>
                    <div id="r-exit" class="bar"></div>
                </div>
                <div id="bot"></div>
            </div>
            <div id="out"></div>
            <script>
                const sc = document.getElementById("sc");
                const snap = () => ["r-cover", "r-contain", "r-entry", "r-exit"]
                    .map(id => Math.round(document.getElementById(id).getBoundingClientRect().width))
                    .join(",");
                sc.scrollTop = 150;
                const a = snap();
                sc.scrollTop = 250;
                const b = snap();
                sc.scrollTop = 350;
                const c = snap();
                document.getElementById("out").textContent = a + "|" + b + "|" + c;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // scrollTop=150: cover 1/6 (117), contain 0% (100), entry 50% (150), exit 0% (100)
        // scrollTop=250: cover 50% (150), contain 50% (150), entry 100% (200), exit 0% (100)
        // scrollTop=350: cover 5/6 (183), contain 100% (200), entry 100% (200), exit 50% (150)
        assert_eq!(
            text_of(&mut host, "out"),
            "117,100,150,100|150,150,200,100|183,200,200,150"
        );
    }

    #[test]
    fn view_timeline_entry_crossing_exit_crossing_and_tall_subject() {
        // scrollport H=200, tall subject h=300 at s=400 inside 1200px content
        // entry [200..400], entry-crossing [200..500], contain [400..500]
        // exit [500..700], exit-crossing [400..700]
        let html = r#"<!doctype html><html><head><style>
            @keyframes grow { from { width: 100px; } to { width: 200px; } }
            * { margin: 0; padding: 0; }
            #sc { width: 300px; height: 200px; overflow-y: auto; }
            #top { height: 400px; }
            #subject { height: 300px; view-timeline: --tall block; }
            #bot { height: 500px; }
            .bar { height: 10px; animation: grow linear both; animation-timeline: --tall; }
            #r-entry { animation-range: entry; }
            #r-ec { animation-range: entry-crossing; }
            #r-contain { animation-range: contain; }
            #r-exit { animation-range: exit; }
            #r-xc { animation-range: exit-crossing; }
        </style></head><body>
            <div id="sc">
                <div id="top"></div>
                <div id="subject">
                    <div id="r-entry" class="bar"></div>
                    <div id="r-ec" class="bar"></div>
                    <div id="r-contain" class="bar"></div>
                    <div id="r-exit" class="bar"></div>
                    <div id="r-xc" class="bar"></div>
                </div>
                <div id="bot"></div>
            </div>
            <div id="out"></div>
            <script>
                const sc = document.getElementById("sc");
                const snap = () => ["r-entry", "r-ec", "r-contain", "r-exit", "r-xc"]
                    .map(id => Math.round(document.getElementById(id).getBoundingClientRect().width))
                    .join(",");
                sc.scrollTop = 350;
                const a = snap();
                sc.scrollTop = 450;
                const b = snap();
                sc.scrollTop = 550;
                const c = snap();
                document.getElementById("out").textContent = a + "|" + b + "|" + c;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // 350: entry 75% (175), ec 50% (150), contain 0% (100), exit 0% (100), xc 0% (100)
        // 450: entry 100% (200), ec 83% (183), contain 50% (150), exit 0% (100), xc 17% (117)
        // 550: entry 100% (200), ec 100% (200), contain 100% (200), exit 25% (125), xc 50% (150)
        assert_eq!(
            text_of(&mut host, "out"),
            "175,150,100,100,100|200,183,150,100,117|200,200,200,125,150"
        );
    }

    #[test]
    fn view_timeline_inset_and_named_view_timeline() {
        // scrollport H=200, subject h=60 at s=300; inset 40px 20px =>
        // entry edge at y=160 (scrollTop=140), exit edge at y=20 (scrollTop=340), cover span=200px
        let html = r#"<!doctype html><html><head><style>
            @keyframes grow { from { width: 100px; } to { width: 200px; } }
            * { margin: 0; padding: 0; }
            #sc { width: 300px; height: 200px; overflow-y: auto; }
            #top { height: 300px; }
            #named {
                height: 60px;
                view-timeline: --ins block;
                view-timeline-inset: 40px 20px;
                animation: grow linear both;
                animation-timeline: --ins;
            }
            #anon {
                height: 60px;
                animation: grow linear both;
                animation-timeline: view(block 40px 20px);
            }
            #bot { height: 500px; }
        </style></head><body>
            <div id="sc">
                <div id="top"></div>
                <div id="named"></div>
                <div id="anon"></div>
                <div id="bot"></div>
            </div>
            <div id="out"></div>
            <script>
                const sc = document.getElementById("sc");
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                sc.scrollTop = 240;
                const a = w("named") + "," + w("anon");
                sc.scrollTop = 340;
                const b = w("named") + "," + w("anon");
                document.getElementById("out").textContent = a + "|" + b;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // named cover=[140..340]: 240->150px, 340->200px; anon s=360 cover=[200..400]: 240->120px, 340->170px
        assert_eq!(text_of(&mut host, "out"), "150,120|200,170");
    }

    #[test]
    fn scroll_animation_range_offsets_fill_modes_and_shorthand_reset() {
        let html = r#"<!doctype html><html><head><style>
            @keyframes grow { from { width: 100px; } to { width: 200px; } }
            * { margin: 0; padding: 0; }
            #sc { width: 300px; height: 100px; overflow-y: auto; }
            .bar { width: 50px; height: 15px; }
            #none-fill {
                animation: grow linear none;
                animation-timeline: scroll(nearest);
                animation-range: 20% 80%;
            }
            #back-fill {
                animation: grow linear backwards;
                animation-timeline: scroll(nearest);
                animation-range-start: 20%;
                animation-range-end: 80%;
            }
            #fwd-fill {
                animation: grow linear forwards;
                animation-timeline: scroll(nearest);
                animation-range: 20% 80%;
            }
            #tl-none {
                animation: grow 1s linear both;
                animation-timeline: none;
            }
            #tl-reset {
                animation-timeline: scroll(nearest);
                animation: grow 1000ms linear both;
            }
            #pad { height: 225px; }
        </style></head><body>
            <div id="sc">
                <div id="none-fill" class="bar"></div>
                <div id="back-fill" class="bar"></div>
                <div id="fwd-fill" class="bar"></div>
                <div id="tl-none" class="bar"></div>
                <div id="tl-reset" class="bar"></div>
                <div id="pad"></div>
            </div>
            <div id="out"></div>
            <script>
                const sc = document.getElementById("sc");
                const snap = () => ["none-fill", "back-fill", "fwd-fill", "tl-none", "tl-reset"]
                    .map(id => Math.round(document.getElementById(id).getBoundingClientRect().width))
                    .join(",");
                // max scroll = 300 - 100 = 200 -> 10% = 20, 50% = 100, 90% = 180
                sc.scrollTop = 20;
                const a = snap();
                sc.scrollTop = 100;
                const b = snap();
                sc.scrollTop = 180;
                const c = snap();
                document.getElementById("out").textContent = a + "|" + b + "|" + c;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // before range (10%): none=50, back=100, fwd=50; mid (50%): all 150; after range (90%): none=50, back=50, fwd=200
        // tl-none stays at base 50; tl-reset was reset by animation shorthand to document timeline at t=0 (100)
        assert_eq!(
            text_of(&mut host, "out"),
            "50,100,50,50,100|150,150,150,50,100|50,50,200,50,100"
        );
    }

    // each animation of a list follows its own timeline over its own range, also on a generated
    // box, and script reads the values painted
    #[test]
    fn each_animation_of_a_list_has_its_own_range() {
        let html = r#"<!doctype html><html><head><style>
            @keyframes fade { from { opacity: 0; } to { opacity: 1; } }
            @keyframes shown { from, to { opacity: 1; } }
            @keyframes out { from { opacity: 1; } to { opacity: 0; } }
            * { margin: 0; padding: 0; }
            @property --at { syntax: "<length>"; inherits: false; initial-value: 0px; }
            @keyframes move { from { --at: 0px; } to { --at: 60px; } }
            :root { scroll-timeline-name: --page; }
            #out { animation: move linear both; animation-timeline: scroll(root); }
            body { height: 1300px; background: #ffffff; }
            div { position: fixed; left: 0; width: 40px; height: 20px; }
            #head { top: 0; }
            #head::after {
                content: ""; position: absolute; inset: 0; background: #0000ff; opacity: 0;
                animation-name: fade, shown;
                animation-duration: auto;
                animation-timing-function: linear;
                animation-timeline: --page;
                animation-range: 0 100px, 100px calc(100% + 1px);
            }
            #edge {
                top: 40px; background: #00ff00; opacity: 0;
                animation-name: none, fade, out;
                animation-fill-mode: none, none, both;
                animation-timing-function: linear;
                animation-timeline: scroll();
                animation-range: 0 1px, 0 500px, calc(100% - 500px) 100%;
            }
        </style></head><body>
            <div id="head"></div><div id="edge"></div><p id="out"></p>
            <script>
                const read = (id, part) => getComputedStyle(document.getElementById(id), part).opacity;
                const seen = [0, 50, 500, 750, 1000].map(y => {
                    window.scrollTo(0, y);
                    return read("head", "::after") + "," + read("edge");
                });
                window.scrollTo(0, 500);
                const out = document.getElementById("out");
                seen.push(getComputedStyle(out).getPropertyValue("--at"));
                out.textContent = seen.join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "0,1|0.5,1|1,1|1,0.5|1,0|30px");
        assert_eq!(pixel_at(&canvas, 10, 10)[..3], [0, 0, 255]);
    }

    #[test]
    fn scroll_timeline_with_at_property_and_css_supports() {
        let html = r#"<!doctype html><html><head><style>
            @property --prog { syntax: "<length>"; inherits: false; initial-value: 20px; }
            @keyframes grow-prop { from { --prog: 20px; } to { --prog: 220px; } }
            * { margin: 0; padding: 0; }
            #sc { width: 250px; height: 100px; overflow-y: auto; }
            #bar {
                width: var(--prog);
                height: 20px;
                animation: grow-prop linear both;
                animation-timeline: scroll(nearest);
            }
            #pad { height: 280px; }
            .s { width: 10px; height: 5px; }
            @supports (animation-timeline: scroll()) and (animation-timeline: view(block 10%)) {
                #s1 { width: 55px; }
            }
            @supports (scroll-timeline-name: --x) and (view-timeline-inset: 10px 20px) and (timeline-scope: --x) {
                #s2 { width: 66px; }
            }
            @supports (animation-range: entry 0% exit 100%) {
                #s3 { width: 77px; }
            }
            @supports (animation-timeline: scroll(invalid-source)) {
                #s4 { width: 88px; }
            }
        </style></head><body>
            <div id="sc">
                <div id="bar"></div>
                <div id="pad"></div>
            </div>
            <div id="s1" class="s"></div>
            <div id="s2" class="s"></div>
            <div id="s3" class="s"></div>
            <div id="s4" class="s"></div>
            <div id="out"></div>
            <script>
                document.getElementById("sc").scrollTop = 100;
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent =
                    ["bar", "s1", "s2", "s3", "s4"].map(w).join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "120,55,66,77,10");
    }
}

mod svg_foreign_object {
    use super::*;

    #[test]
    fn svg_foreign_object_html_css_block_flex_and_text() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            svg { display: block; }
            .row { display: flex; width: 100%; height: 100%; }
            .left { flex: 1; background: #ff0000; }
            .right { flex: 1; background: #0000ff; border: 10px solid #00aa00; }
        </style></head><body>
            <svg width="240" height="140" viewBox="0 0 240 140">
                <foreignObject x="20" y="20" width="160" height="80">
                    <div xmlns="http://www.w3.org/1999/xhtml" class="row">
                        <div id="left" class="left"></div>
                        <div id="right" class="right"></div>
                    </div>
                </foreignObject>
            </svg>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return [b.left, b.top, b.width, b.height].map(Math.round).join(",");
                };
                document.getElementById("out").textContent = r("left") + "|" + r("right");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // flex:1 distributes remaining 140px after right's 20px border => left 70px, right 90px
        assert_eq!(text_of(&mut host, "out"), "20,20,70,80|90,20,90,80");
        assert_eq!(&pixel_at(&canvas, 10, 50)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 55, 60)[..3], &[255, 0, 0]);
        // right border green at (95,60), inner blue at (135,60)
        assert_eq!(&pixel_at(&canvas, 95, 60)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 135, 60)[..3], &[0, 0, 255]);
    }

    #[test]
    fn svg_foreign_object_viewbox_and_group_transforms() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="200" height="200" viewBox="0 0 100 100">
                <foreignObject x="10" y="10" width="20" height="20">
                    <div style="width: 20px; height: 20px; background: #ff0000;"></div>
                </foreignObject>
                <g transform="translate(80, 20) rotate(90)">
                    <foreignObject x="0" y="0" width="40" height="20">
                        <div style="width: 40px; height: 20px; background: #0000ff;"></div>
                    </foreignObject>
                </g>
            </svg>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // viewBox 2x scale maps (10..30, 10..30) to (20..60, 20..60)
        assert_eq!(&pixel_at(&canvas, 40, 40)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 70, 40)[..3], &[255, 255, 255]);
        // rotate(90) around (80,20) maps (0..40, 0..20) to user (60..80, 20..60) -> screen (120..160, 40..120)
        assert_eq!(&pixel_at(&canvas, 140, 80)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 180, 80)[..3], &[255, 255, 255]);
    }

    #[test]
    fn svg_foreign_object_painters_order_between_svg_shapes() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="200" height="120" viewBox="0 0 200 120">
                <rect x="10" y="10" width="120" height="100" fill="#ff0000"/>
                <foreignObject x="40" y="20" width="100" height="80">
                    <div style="width: 100px; height: 80px; background: #0000ff;"></div>
                </foreignObject>
                <rect x="90" y="30" width="80" height="60" fill="#00aa00"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // red behind foreignObject, blue in middle, green on top
        assert_eq!(&pixel_at(&canvas, 25, 50)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 65, 50)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 115, 50)[..3], &[0, 170, 0]);
    }

    #[test]
    fn svg_foreign_object_overflow_clip_visible_and_zero_dimensions() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="300" height="120" viewBox="0 0 300 120">
                <foreignObject x="10" y="10" width="40" height="40">
                    <div style="width: 90px; height: 40px; background: #ff0000;"></div>
                </foreignObject>
                <foreignObject x="120" y="10" width="40" height="40" style="overflow: visible;">
                    <div style="width: 90px; height: 40px; background: #0000ff;"></div>
                </foreignObject>
                <foreignObject x="10" y="70" width="0" height="40" style="overflow: visible;">
                    <div style="width: 60px; height: 40px; background: #00aa00;"></div>
                </foreignObject>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // default overflow:hidden clips red at x=50
        assert_eq!(&pixel_at(&canvas, 30, 30)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 70, 30)[..3], &[255, 255, 255]);
        // overflow:visible paints blue past x=160 to x=210
        assert_eq!(&pixel_at(&canvas, 140, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 185, 30)[..3], &[0, 0, 255]);
        // width=0 suppresses foreignObject completely
        assert_eq!(&pixel_at(&canvas, 30, 90)[..3], &[255, 255, 255]);
    }

    #[test]
    fn svg_foreign_object_with_clip_path_opacity_and_filter() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="320" height="120" viewBox="0 0 320 120">
                <defs>
                    <clipPath id="half">
                        <rect x="10" y="10" width="40" height="80"/>
                    </clipPath>
                    <filter id="gray">
                        <feColorMatrix type="saturate" values="0"/>
                    </filter>
                </defs>
                <foreignObject x="10" y="10" width="80" height="80" clip-path="url(#half)">
                    <div style="width: 80px; height: 80px; background: #ff0000;"></div>
                </foreignObject>
                <g opacity="0.5">
                    <foreignObject x="110" y="10" width="80" height="80">
                        <div style="width: 80px; height: 80px; background: #ff0000;"></div>
                    </foreignObject>
                </g>
                <foreignObject x="210" y="10" width="80" height="80" filter="url(#gray)">
                    <div style="width: 80px; height: 80px; background: #ff0000;"></div>
                </foreignObject>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // clipped left half red, right half white
        assert_eq!(&pixel_at(&canvas, 30, 50)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 70, 50)[..3], &[255, 255, 255]);
        // 50% red over white => ~(255, 128, 128)
        let semi = pixel_at(&canvas, 150, 50);
        assert!(
            semi[0] > 245 && (semi[1] as i32 - 128).abs() <= 4 && (semi[2] as i32 - 128).abs() <= 4,
            "semi: {semi:?}"
        );
        // desaturated red => neutral gray with r == g == b
        let gray = pixel_at(&canvas, 250, 50);
        assert!(
            (gray[0] as i32 - gray[1] as i32).abs() <= 2
                && (gray[1] as i32 - gray[2] as i32).abs() <= 2
                && gray[0] > 30
                && gray[0] < 100,
            "gray: {gray:?}"
        );
    }
}

mod svg_filter_and_compositing_polish {
    use super::*;

    #[test]
    fn svg_filter_color_interpolation_srgb_vs_linear_rgb() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="300" height="100" viewBox="0 0 300 100">
                <defs>
                    <filter id="f-srgb" color-interpolation-filters="sRGB">
                        <feColorMatrix type="saturate" values="0"/>
                    </filter>
                    <filter id="f-lin" color-interpolation-filters="linearRGB">
                        <feColorMatrix type="saturate" values="0"/>
                    </filter>
                    <filter id="f-override" color-interpolation-filters="sRGB">
                        <feColorMatrix type="saturate" values="0" style="color-interpolation-filters: linearRGB;"/>
                    </filter>
                </defs>
                <rect x="10" y="10" width="60" height="60" fill="#ff0000" filter="url(#f-srgb)"/>
                <rect x="100" y="10" width="60" height="60" fill="#ff0000" filter="url(#f-lin)"/>
                <rect x="190" y="10" width="60" height="60" fill="#ff0000" filter="url(#f-override)"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        let srgb = pixel_at(&canvas, 40, 40);
        let lin = pixel_at(&canvas, 130, 40);
        let ovr = pixel_at(&canvas, 220, 40);
        // sRGB luminance of #ff0000 is 0.2126*255 ~= 54; linearRGB encodes 0.2126^(1/2.4) ~= 127
        assert!(
            (srgb[0] as i32 - 54).abs() <= 4 && srgb[0] == srgb[1],
            "srgb: {srgb:?}"
        );
        assert!(
            (lin[0] as i32 - 127).abs() <= 6 && lin[0] == lin[1],
            "lin: {lin:?}"
        );
        assert!(
            (ovr[0] as i32 - 127).abs() <= 6 && ovr[0] == ovr[1],
            "override: {ovr:?}"
        );
    }

    #[test]
    fn svg_filter_color_matrix_alpha_bias_hue_rotate_and_luminance_to_alpha() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="320" height="100" viewBox="0 0 320 100">
                <defs>
                    <filter id="bias" x="0" y="0" width="100%" height="100%">
                        <feColorMatrix type="matrix" values="0 0 0 0 0  0 0 0 0 0  0 0 0 0 1  0 0 0 0 1"/>
                    </filter>
                    <filter id="hue">
                        <feColorMatrix type="hueRotate" values="120"/>
                    </filter>
                    <filter id="lum">
                        <feColorMatrix type="luminanceToAlpha"/>
                    </filter>
                </defs>
                <g filter="url(#bias)">
                    <rect x="10" y="10" width="60" height="60" fill="none"/>
                </g>
                <rect x="100" y="10" width="60" height="60" fill="#ff0000" filter="url(#hue)"/>
                <rect x="190" y="10" width="60" height="60" fill="#ffffff" filter="url(#lum)"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // non-zero alpha bias turns transparent pixels solid blue
        let bias = pixel_at(&canvas, 40, 40);
        assert!(
            bias[2] > 240 && bias[0] < 10 && bias[1] < 10,
            "alpha bias: {bias:?}"
        );
        // hueRotate(120) rotates red to luminance-matched green (~113)
        let hue = pixel_at(&canvas, 130, 40);
        assert!(
            hue[0] < 10 && (i32::from(hue[1]) - 113).abs() <= 4 && hue[2] < 10,
            "hueRotate 120: {hue:?}"
        );
        // luminanceToAlpha on white produces alpha=1 black (0,0,0)
        let lum = pixel_at(&canvas, 220, 40);
        assert!(
            lum[0] < 10 && lum[1] < 10 && lum[2] < 10,
            "luminanceToAlpha: {lum:?}"
        );
    }

    #[test]
    fn svg_filter_gaussian_blur_edge_mode_and_anisotropic_std_deviation() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="360" height="120" viewBox="0 0 360 120">
                <defs>
                    <filter id="enone" x="0%" y="0%" width="100%" height="100%">
                        <feGaussianBlur stdDeviation="8" edgeMode="none"/>
                    </filter>
                    <filter id="edup" x="0%" y="0%" width="100%" height="100%">
                        <feGaussianBlur stdDeviation="8" edgeMode="duplicate"/>
                    </filter>
                    <filter id="ewrap" x="0%" y="0%" width="100%" height="100%">
                        <feGaussianBlur stdDeviation="8 0" edgeMode="wrap"/>
                    </filter>
                    <filter id="aniso" x="-50%" y="-50%" width="200%" height="200%">
                        <feGaussianBlur stdDeviation="10 0"/>
                    </filter>
                </defs>
                <rect x="10" y="10" width="60" height="60" fill="#ff0000" filter="url(#enone)"/>
                <rect x="100" y="10" width="60" height="60" fill="#ff0000" filter="url(#edup)"/>
                <g filter="url(#ewrap)">
                    <rect x="10" y="80" width="30" height="30" fill="#ff0000"/>
                    <rect x="40" y="80" width="30" height="30" fill="#0000ff"/>
                </g>
                <rect x="220" y="30" width="40" height="40" fill="#0000ff" filter="url(#aniso)"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // edgeMode=none fades the left edge against transparent (pinkish over white), duplicate keeps solid red
        let edge_none = pixel_at(&canvas, 11, 40);
        let edge_dup = pixel_at(&canvas, 101, 40);
        assert!(
            edge_none[1] > 60,
            "edgeMode=none bleeds transparent at edge: {edge_none:?}"
        );
        assert!(
            edge_dup[0] > 245 && edge_dup[1] < 10,
            "edgeMode=duplicate stays solid red: {edge_dup:?}"
        );
        // edgeMode=wrap wraps right-edge blue into left-edge red (purple blend at x=11)
        let edge_wrap = pixel_at(&canvas, 11, 95);
        assert!(
            edge_wrap[0] > 90 && edge_wrap[2] > 70,
            "edgeMode=wrap blends opposite edge: {edge_wrap:?}"
        );
        // anisotropic stdDeviation="10 0" blurs horizontally outside rect (x=214) but stays crisp vertically (y=28)
        let horiz_bleed = pixel_at(&canvas, 214, 50);
        let vert_crisp = pixel_at(&canvas, 240, 28);
        assert!(
            horiz_bleed[0] < 230 && horiz_bleed[2] > 200,
            "horizontal blur spills: {horiz_bleed:?}"
        );
        assert_eq!(
            &vert_crisp[..3],
            &[255, 255, 255],
            "vertical stays crisp: {vert_crisp:?}"
        );
    }

    #[test]
    fn svg_filter_drop_shadow_two_axis_std_deviation_and_css_flood() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
            #ds-css { flood-color: #00aa00; flood-opacity: 0.5; }
        </style></head><body>
            <svg width="240" height="140" viewBox="0 0 240 140">
                <defs>
                    <filter id="ds" x="-50%" y="-50%" width="250%" height="250%">
                        <feDropShadow id="ds-css" dx="20" dy="20" stdDeviation="6 0"/>
                    </filter>
                </defs>
                <rect x="20" y="20" width="40" height="40" fill="#ff0000" filter="url(#ds)"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // original red rect sits on top of shadow
        assert_eq!(&pixel_at(&canvas, 35, 35)[..3], &[255, 0, 0]);
        // shadow at (40..80, 40..80) tinted 50% green over white => ~(128, 212, 128)
        let sh = pixel_at(&canvas, 65, 65);
        assert!(
            i32::from(sh[1]) > i32::from(sh[0]) + 60 && sh[0] > 90 && sh[0] < 165,
            "css flood shadow: {sh:?}"
        );
        // stdDeviation="6 0" blurs shadow horizontally past x=80 but stays crisp below y=80
        let sh_horiz = pixel_at(&canvas, 84, 65);
        let sh_below = pixel_at(&canvas, 65, 82);
        assert!(
            i32::from(sh_horiz[1]) > i32::from(sh_horiz[0]) + 5,
            "shadow blurred horizontally: {sh_horiz:?}"
        );
        assert_eq!(
            &sh_below[..3],
            &[255, 255, 255],
            "shadow crisp vertically: {sh_below:?}"
        );
    }

    #[test]
    fn svg_filter_fe_blend_extended_modes_and_primitive_subregions() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            svg { display: block; }
        </style></head><body>
            <svg width="320" height="120" viewBox="0 0 320 120">
                <defs>
                    <filter id="diff" x="0%" y="0%" width="100%" height="100%">
                        <feFlood flood-color="#ff00ff" result="f"/>
                        <feBlend in="SourceGraphic" in2="f" mode="difference"/>
                    </filter>
                    <filter id="sub" x="0%" y="0%" width="100%" height="100%">
                        <feFlood x="0%" y="0%" width="50%" height="100%" flood-color="#0000ff" result="half"/>
                        <feMerge>
                            <feMergeNode in="SourceGraphic"/>
                            <feMergeNode in="half"/>
                        </feMerge>
                    </filter>
                </defs>
                <rect x="10" y="10" width="80" height="80" fill="#ff0000" filter="url(#diff)"/>
                <rect x="120" y="10" width="80" height="80" fill="#ff0000" filter="url(#sub)"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // difference(#ff0000, #ff00ff) == |1-1, 0-0, 0-1| == #0000ff
        let diff = pixel_at(&canvas, 50, 50);
        assert!(
            diff[2] > 240 && diff[0] < 10 && diff[1] < 10,
            "feBlend difference: {diff:?}"
        );
        // feFlood subregion covers left 50% (120..160) in blue, leaving right 50% (160..200) red
        assert_eq!(&pixel_at(&canvas, 140, 50)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 180, 50)[..3], &[255, 0, 0]);
    }
}

mod selectors_level_4_has {
    use super::*;

    #[test]
    fn has_complex_descendant_and_child_relative_selectors() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            .card { width: 40px; height: 20px; background: #cccccc; }
            .card:has(> .inner .leaf) { width: 120px; background: #00aa00; }
            .box { width: 40px; height: 20px; }
            .box:has(.mid > .deep) { width: 90px; }
        </style></head><body>
            <div id="match1" class="card"><div class="inner"><span><em class="leaf">x</em></span></div></div>
            <div id="miss1" class="card"><div class="wrap"><div class="inner"><em class="leaf">x</em></div></div></div>
            <div class="mid">
                <div id="outer_miss" class="box"><div class="deep"></div></div>
                <div id="inner_hit" class="box"><div class="mid"><div class="deep"></div></div></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("match1"), w("miss1"), w("outer_miss"), w("inner_hit")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // .mid outside #outer_miss must not satisfy #outer_miss:has(.mid > .deep)
        assert_eq!(text_of(&mut host, "out"), "120,40,40,90");
        assert_eq!(&pixel_at(&canvas, 60, 10)[..3], &[0, 170, 0]);
    }

    #[test]
    fn has_next_and_subsequent_sibling_relative_selectors() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            .item { width: 30px; height: 15px; }
            .item:has(+ .trigger) { width: 80px; }
            .item:has(+ .mid + .end) { width: 110px; }
            .item:has(~ .later) { height: 40px; }
        </style></head><body>
            <div id="a" class="item"></div>
            <div id="b" class="item mid"></div>
            <div id="c" class="item"></div>
            <div id="d" class="item"></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                const dims = id => {
                    const r = document.getElementById(id).getBoundingClientRect();
                    return Math.round(r.width) + "x" + Math.round(r.height);
                };
                const report = () => {
                    document.getElementById("out").textContent =
                        [dims("a"), dims("b"), dims("c"), dims("d")].join(",");
                };
                report();
                document.getElementById("snap").addEventListener("click", () => {
                    document.getElementById("c").classList.add("end");
                    document.getElementById("d").classList.add("later");
                    document.getElementById("b").classList.add("trigger");
                    report();
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "30x15,30x15,30x15,30x15");
        snap(&mut host);
        let _ = render_frame(&mut host);
        // a matches + .mid + .end (110) and ~ .later (40); b and c match ~ .later (40); d is itself .later
        assert_eq!(text_of(&mut host, "out"), "110x40,30x40,30x40,30x15");
    }

    #[test]
    fn has_invalidates_ancestors_and_siblings_without_stale_cache() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            .group { width: 50px; height: 20px; background: #eeeeee; }
            .group:has(.flag) { width: 150px; background: #0000ff; }
            .lead { width: 40px; height: 20px; }
            .lead:has(+ .group .flag) { width: 130px; }
        </style></head><body>
            <div id="lead" class="lead"></div>
            <div id="g1" class="group"><div id="leaf"></div></div>
            <div id="g2" class="group"><div></div></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                let step = 0;
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                const report = () => {
                    document.getElementById("out").textContent = [w("lead"), w("g1"), w("g2")].join(",");
                };
                report();
                document.getElementById("snap").addEventListener("click", () => {
                    step += 1;
                    const leaf = document.getElementById("leaf");
                    if (step === 1) {
                        leaf.classList.add("flag");
                    } else if (step === 2) {
                        leaf.classList.remove("flag");
                    } else {
                        const child = document.createElement("span");
                        child.className = "flag";
                        document.getElementById("g2").appendChild(child);
                    }
                    report();
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "40,50,50");
        snap(&mut host);
        let canvas = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "130,150,50");
        assert_eq!(&pixel_at(&canvas, 100, 25)[..3], &[0, 0, 255]);
        snap(&mut host);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "40,50,50");
        snap(&mut host);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "40,50,150");
    }

    #[test]
    fn has_rejects_nested_has_and_pseudo_elements() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            .a, .b, .c { width: 40px; height: 20px; }
            .a:has(:has(.x)) { width: 199px; }
            .b:has(::before) { width: 199px; }
            .c:not(:has(.missing)) { width: 125px; }
            .c:is(:has(.hit), .never) { height: 55px; }
        </style></head><body>
            <div id="a" class="a"><div><span class="x"></span></div></div>
            <div id="b" class="b"><span>hi</span></div>
            <div id="c" class="c"><span class="hit"></span></div>
            <div id="out"></div>
            <script>
                const r = id => document.getElementById(id).getBoundingClientRect();
                document.getElementById("out").textContent = [
                    Math.round(r("a").width),
                    Math.round(r("b").width),
                    Math.round(r("c").width),
                    Math.round(r("c").height)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "40,40,125,55");
    }

    #[test]
    fn nth_child_and_nth_last_child_of_selector_list() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            .row { width: 20px; height: 10px; }
            .row:nth-child(2n+1 of .hot) { width: 90px; }
            .row:nth-child(2 OF .hot, .warm) { height: 30px; }
            .row:nth-last-child(1 of .hot) { width: 140px; }
            .row:nth-child(1 of [data-tag="a of b"]) { height: 45px; }
        </style></head><body>
            <div id="r0" class="row"></div>
            <div id="r1" class="row hot"></div>
            <div id="r2" class="row warm"></div>
            <div id="r3" class="row hot"></div>
            <div id="r4" class="row hot" data-tag="a of b"></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                const d = id => {
                    const r = document.getElementById(id).getBoundingClientRect();
                    return Math.round(r.width) + "x" + Math.round(r.height);
                };
                const report = () => {
                    document.getElementById("out").textContent =
                        ["r0","r1","r2","r3","r4"].map(d).join(",");
                };
                report();
                document.getElementById("snap").addEventListener("click", () => {
                    document.getElementById("r4").classList.remove("hot");
                    report();
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // .hot elements: r1(#1 -> 90), r3(#2 -> 20), r4(#3 -> last hot 140, attr match -> 45)
        // .hot/.warm: r1(#1), r2(#2 -> height 30)
        assert_eq!(text_of(&mut host, "out"), "20x10,90x10,20x30,20x10,140x45");
        snap(&mut host);
        let _ = render_frame(&mut host);
        // after removing .hot from r4, r3 becomes last .hot (width 140)
        assert_eq!(text_of(&mut host, "out"), "20x10,90x10,20x30,140x10,20x45");
    }

    #[test]
    fn nth_child_of_rejects_pseudo_elements_and_supports_nested_has() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            .card { width: 30px; height: 15px; }
            .card:nth-child(1 of ::before) { width: 199px; }
            .card:nth-child(odd of .card:has(.badge)) { width: 115px; }
        </style></head><body>
            <div id="c1" class="card"></div>
            <div id="c2" class="card"><span class="badge"></span></div>
            <div id="c3" class="card"><span class="badge"></span></div>
            <div id="c4" class="card"><span class="badge"></span></div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [w("c1"), w("c2"), w("c3"), w("c4")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "30,115,30,115");
    }
}

mod selectors_level_4_user_validity {
    use super::*;

    #[test]
    fn valid_and_invalid_constraint_validation_pseudo_classes() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            input { display: block; width: 40px; height: 20px; border: 0; }
            input:valid { width: 100px; }
            input:invalid { width: 60px; }
        </style></head><body>
            <input id="req_empty" required>
            <input id="req_filled" required value="ok">
            <input id="email_bad" type="email" value="not-an-email">
            <input id="email_ok" type="email" value="a@b.example">
            <input id="num_oob" type="number" min="5" max="10" value="12">
            <input id="pat_ok" pattern="[a-z]{3}" value="abc">
            <input id="dis_req" required disabled>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("req_empty"), w("req_filled"), w("email_bad"),
                    w("email_ok"), w("num_oob"), w("pat_ok"), w("dis_req")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // disabled inputs are barred from constraint validation so they match neither :valid nor :invalid
        assert_eq!(text_of(&mut host, "out"), "60,100,60,100,60,100,40");
    }

    #[test]
    fn user_valid_and_user_invalid_wait_for_interaction_and_clear_on_reset() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            input { display: block; width: 50px; height: 20px; border: 0; background: #cccccc; }
            input:invalid { height: 24px; }
            input:user-invalid { width: 90px; background: #ff0000; }
            input:user-valid { width: 130px; background: #00aa00; }
        </style></head><body>
            <form id="f">
                <input id="name" type="text" required value="">
            </form>
            <button id="reset_btn">r</button>
            <div id="out"></div>
            <script>
                const report = () => {
                    const el = document.getElementById("name");
                    const r = el.getBoundingClientRect();
                    document.getElementById("out").textContent = [
                        Math.round(r.width),
                        Math.round(r.height),
                        el.matches(":invalid") ? 1 : 0,
                        el.matches(":user-invalid") ? 1 : 0,
                        el.matches(":user-valid") ? 1 : 0
                    ].join(",");
                };
                report();
                document.getElementById("name").addEventListener("input", report);
                document.getElementById("reset_btn").addEventListener("click", () => {
                    document.getElementById("f").reset();
                    report();
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // pristine: :invalid matches, but neither :user-invalid nor :user-valid matches
        assert_eq!(text_of(&mut host, "out"), "50,24,1,0,0");

        // focus and type "a" -> valid + interacted => :user-valid
        assert!(host.click_id("name").expect("focus input"));
        let _ = host
            .input(InputEvent::TextInput {
                text: "a".to_string(),
            })
            .expect("type a");
        let canvas = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "130,20,0,0,1");
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[0, 170, 0]);

        // backspace back to empty -> still interacted, now invalid => :user-invalid
        let _ = host
            .input(InputEvent::KeyDown {
                key: "Backspace".to_string(),
            })
            .expect("backspace");
        let canvas = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "90,24,1,1,0");
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[255, 0, 0]);

        // form.reset() clears user-interacted state back to pristine
        assert!(host.click_id("reset_btn").expect("click reset"));
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "50,24,1,0,0");
    }

    #[test]
    fn user_invalid_transitions_to_user_valid_on_valid_input_edit() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            input { display: block; width: 40px; height: 20px; border: 0; }
            input:user-invalid { width: 85px; }
            input:user-valid { width: 145px; }
        </style></head><body>
            <input id="mail" type="email" required value="">
            <div id="out"></div>
            <script>
                const report = () => {
                    const r = document.getElementById("mail").getBoundingClientRect();
                    document.getElementById("out").textContent = String(Math.round(r.width));
                };
                report();
                document.getElementById("mail").addEventListener("input", report);
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "40");

        assert!(host.click_id("mail").expect("focus mail"));
        let _ = host
            .input(InputEvent::TextInput {
                text: "bad".to_string(),
            })
            .expect("type bad");
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "85");

        let _ = host
            .input(InputEvent::TextInput {
                text: "@ok.dev".to_string(),
            })
            .expect("type domain");
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "145");
    }

    #[test]
    fn css_supports_selectors_level_4_and_transitions_level_2() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            div { width: 10px; height: 10px; }
            @supports (transition-behavior: allow-discrete) { #a { width: 50px; } }
            @supports (transition-behavior: normal) { #b { width: 60px; } }
            @supports (transition-behavior: bogus) { #c { width: 99px; } }
            @supports (overlay: auto) { #d { width: 70px; } }
            @supports (overlay: bogus) { #e { width: 99px; } }
        </style></head><body>
            <div id="a"></div><div id="b"></div><div id="c"></div><div id="d"></div><div id="e"></div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("a"), w("b"), w("c"), w("d"), w("e"),
                    CSS.supports("transition-behavior", "allow-discrete") ? 1 : 0,
                    CSS.supports("overlay", "auto") ? 1 : 0
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "50,60,10,70,10,1,1");
    }
}

mod starting_style_and_discrete_transitions {
    use super::*;

    #[test]
    fn starting_style_drives_entry_transition_on_initial_render() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #card {
                width: 100px; height: 60px;
                background: #0000ff;
                opacity: 1;
                transition: opacity 200ms linear;
            }
            @starting-style {
                #card { opacity: 0; }
            }
        </style></head><body>
            <div id="card"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        // t=0: starting style applies opacity 0 => white canvas
        let c0 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c0, 50, 30)[..3], &[255, 255, 255]);

        // t=100ms: halfway between opacity 0 and 1 => ~(128, 128, 255)
        host.input(InputEvent::AdvanceTime(100))
            .expect("advance 100ms");
        let c1 = render_frame(&mut host);
        let mid = pixel_at(&c1, 50, 30);
        assert!(
            mid[0] > 105 && mid[0] < 150 && mid[2] > 245,
            "mid opacity pixel: {mid:?}"
        );

        // t=250ms: finished => solid blue, and subsequent idle frames reuse cache cleanly
        host.input(InputEvent::AdvanceTime(150))
            .expect("advance 150ms");
        let c2 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c2, 50, 30)[..3], &[0, 0, 255]);
        host.input(InputEvent::AdvanceTime(50))
            .expect("advance 50ms");
        assert!(
            host.render().expect("idle render").is_none(),
            "finished @starting-style transition should stop waking frames and resume caching"
        );
    }

    #[test]
    fn starting_style_triggers_on_display_none_to_block_and_dynamic_insert() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            .panel {
                width: 80px; height: 40px;
                background: #ff0000;
                opacity: 1;
                transition: opacity 200ms linear;
            }
            .hidden { display: none; }
            @starting-style {
                .panel { opacity: 0; }
            }
        </style></head><body>
            <div id="p1" class="panel hidden"></div>
            <div id="wrap"></div>
            <button id="snap">s</button>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    document.getElementById("p1").classList.remove("hidden");
                    const p2 = document.createElement("div");
                    p2.id = "p2";
                    p2.className = "panel";
                    document.getElementById("wrap").appendChild(p2);
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);

        snap(&mut host);
        // right when revealed/inserted, @starting-style sets opacity 0 on both p1 and p2
        let c0 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c0, 20, 20)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&c0, 20, 60)[..3], &[255, 255, 255]);

        host.input(InputEvent::AdvanceTime(100)).expect("mid");
        let c1 = render_frame(&mut host);
        let m1 = pixel_at(&c1, 20, 20);
        let m2 = pixel_at(&c1, 20, 60);
        assert!(m1[0] > 245 && m1[1] > 105 && m1[1] < 150, "p1 mid: {m1:?}");
        assert!(m2[0] > 245 && m2[1] > 105 && m2[1] < 150, "p2 mid: {m2:?}");

        host.input(InputEvent::AdvanceTime(150)).expect("end");
        let c2 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c2, 20, 20)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&c2, 20, 60)[..3], &[255, 0, 0]);
    }

    #[test]
    fn starting_style_nested_inside_rule_and_media_query() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            .box {
                width: 120px; height: 40px;
                background: #00aa00;
                transition: width 200ms linear;
                @starting-style {
                    width: 20px;
                }
            }
        </style></head><body>
            <div id="b" class="box"></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                const report = () => {
                    document.getElementById("out").textContent =
                        String(Math.round(document.getElementById("b").getBoundingClientRect().width));
                };
                document.getElementById("snap").addEventListener("click", report);
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "20");

        host.input(InputEvent::AdvanceTime(100)).expect("mid");
        let _ = render_frame(&mut host);
        snap(&mut host);
        let w = parse_f32_text(&mut host, "out");
        assert!(
            (w - 70.0).abs() <= 3.0,
            "expected ~70px at midpoint, got {w}"
        );

        host.input(InputEvent::AdvanceTime(150)).expect("end");
        let _ = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "120");
    }

    #[test]
    fn transition_behavior_allow_discrete_display_entry_and_exit() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #disc {
                width: 80px; height: 40px;
                background: #0000ff;
                opacity: 1;
                display: block;
                transition: opacity 200ms linear, display 200ms allow-discrete;
            }
            #disc.gone { opacity: 0; display: none; }
            #norm {
                width: 80px; height: 40px;
                background: #ff0000;
                display: block;
                transition: display 200ms normal;
            }
            #norm.gone { display: none; }
        </style></head><body>
            <div id="disc"></div>
            <div id="norm"></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                let phase = 0;
                const report = () => {
                    const dw = Math.round(document.getElementById("disc").getBoundingClientRect().width);
                    const nw = Math.round(document.getElementById("norm").getBoundingClientRect().width);
                    document.getElementById("out").textContent = dw + "," + nw;
                };
                report();
                document.getElementById("snap").addEventListener("click", () => {
                    phase += 1;
                    if (phase === 1) {
                        document.getElementById("disc").classList.add("gone");
                        document.getElementById("norm").classList.add("gone");
                    }
                    report();
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "80,80");

        // trigger exit and sample transition start at t=1: #norm drops immediately (0), #disc stays rendered (80)
        snap(&mut host);
        host.input(InputEvent::AdvanceTime(1))
            .expect("sample exit start");
        host.input(InputEvent::AdvanceTime(100)).expect("mid exit");
        let c1 = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "80,0");
        let mid = pixel_at(&c1, 20, 20);
        assert!(
            mid[2] > 240 && mid[0] > 105 && mid[0] < 150,
            "mid exit fade: {mid:?}"
        );

        // after 200ms: #disc flips to display: none
        host.input(InputEvent::AdvanceTime(150)).expect("end exit");
        let c2 = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "0,0");
        assert_eq!(&pixel_at(&c2, 20, 20)[..3], &[255, 255, 255]);
    }

    #[test]
    fn transition_behavior_allow_discrete_all_and_discrete_keywords() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            #flex {
                display: flex;
                flex-direction: row;
                transition: all 200ms linear;
                transition-behavior: allow-discrete;
            }
            #flex.col { flex-direction: column; }
            #flex > div { width: 40px; height: 20px; }
        </style></head><body>
            <div id="flex"><div id="a"></div><div id="b"></div></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                let toggled = false;
                const report = () => {
                    const b = document.getElementById("b").getBoundingClientRect();
                    document.getElementById("out").textContent = Math.round(b.left) + "," + Math.round(b.top);
                };
                report();
                document.getElementById("snap").addEventListener("click", () => {
                    if (!toggled) {
                        toggled = true;
                        document.getElementById("flex").classList.add("col");
                    }
                    report();
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "40,0");

        snap(&mut host);
        host.input(InputEvent::AdvanceTime(1))
            .expect("sample discrete start");
        // at 25% (50ms < 50% midpoint): still row (b at 40,0)
        host.input(InputEvent::AdvanceTime(50)).expect("50ms");
        let _ = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "40,0");

        // at 60% (120ms >= 50% midpoint): flipped to column (b at 0,20)
        host.input(InputEvent::AdvanceTime(70)).expect("120ms");
        let _ = render_frame(&mut host);
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "0,20");
    }

    #[test]
    fn transition_behavior_allow_discrete_overlay_keeps_popover_in_top_layer() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #cover {
                position: fixed; left: 0; top: 0; width: 120px; height: 80px;
                z-index: 9999; background: #ff0000;
            }
            #pop {
                position: fixed; left: 10px; top: 10px; width: 60px; height: 40px;
                border: 0; background: #0000ff; opacity: 1;
                transition: opacity 200ms linear, display 200ms allow-discrete, overlay 200ms allow-discrete;
            }
            #pop:not(:popover-open) { opacity: 0; }
        </style></head><body>
            <div id="cover"></div>
            <div id="pop" popover="manual"></div>
            <button id="snap">s</button>
            <script>
                const pop = document.getElementById("pop");
                pop.showPopover();
                document.getElementById("snap").addEventListener("click", () => {
                    pop.hidePopover();
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        // open in top layer => blue popover covers z-index: 9999 red cover
        let c0 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c0, 30, 30)[..3], &[0, 0, 255]);

        // closing the popover starts the exit transition while keeping it in the top layer at t=100ms
        snap(&mut host);
        host.input(InputEvent::AdvanceTime(1))
            .expect("sample close start");
        host.input(InputEvent::AdvanceTime(100)).expect("mid close");
        let c1 = render_frame(&mut host);
        let mid = pixel_at(&c1, 30, 30);
        assert!(
            mid[0] > 100 && mid[0] < 160 && mid[2] > 100 && mid[2] < 160,
            "popover should blend over #cover in top layer during exit: {mid:?}"
        );

        // after 200ms: popover exits top layer and red cover shows solidly
        host.input(InputEvent::AdvanceTime(150)).expect("end close");
        let c2 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c2, 30, 30)[..3], &[255, 0, 0]);
    }
}

mod sticky_and_baseline_conformance {
    use super::*;

    #[test]
    fn sticky_nested_inside_overflow_scroll_containers_and_overflow_clip() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #outer { width: 200px; height: 120px; overflow: auto; }
            #inner { position: sticky; top: 0; width: 180px; height: 80px; overflow: auto; }
            #inner_sticky { position: sticky; top: 10px; width: 100px; height: 20px; background: #00aa00; }
            #inner_tall { height: 200px; }
            #hidden_wrap { height: 60px; overflow: hidden; }
            #hidden_sticky { position: sticky; top: 0; height: 20px; }
            #clip_wrap { height: 100px; overflow: clip; }
            #clip_sticky { position: sticky; top: 5px; height: 20px; }
            #outer_tall { height: 300px; }
        </style></head><body>
            <div id="outer">
                <div id="inner">
                    <div id="inner_sticky"></div>
                    <div id="inner_tall"></div>
                </div>
                <div id="hidden_wrap"><div id="hidden_sticky"></div></div>
                <div id="clip_wrap"><div id="clip_sticky"></div></div>
                <div id="outer_tall"></div>
            </div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                const topOf = id => Math.round(document.getElementById(id).getBoundingClientRect().top);
                document.getElementById("snap").addEventListener("click", () => {
                    const outer = document.getElementById("outer");
                    const inner = document.getElementById("inner");
                    inner.scrollTop = 40;
                    outer.scrollTop = 160;
                    document.getElementById("out").textContent = [
                        topOf("inner"), topOf("inner_sticky"),
                        topOf("hidden_sticky"), topOf("clip_sticky")
                    ].join(",");
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        snap(&mut host);
        let _ = render_frame(&mut host);
        // inner sticks to outer top (0), inner_sticky sticks at top:10 inside inner (10),
        // hidden_sticky is owned by hidden_wrap (scrolled to 80 - 160 = -80),
        // clip_wrap does not trap sticky so clip_sticky sticks at outer top:5 (5)
        assert_eq!(text_of(&mut host, "out"), "0,10,-80,5");
    }

    #[test]
    fn sticky_horizontal_left_right_and_negative_insets() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #hscroll { width: 120px; height: 80px; overflow: auto; }
            #track { display: flex; width: 400px; height: 40px; }
            #hsticky { position: sticky; left: 10px; width: 30px; height: 40px; flex: 0 0 auto; }
            #vscroll { width: 120px; height: 60px; overflow: auto; }
            #neg { position: sticky; top: -5px; width: 80px; height: 20px; }
            #over { position: sticky; top: 15px; bottom: 50px; width: 80px; height: 20px; }
            #vspacer { height: 200px; }
        </style></head><body>
            <div id="hscroll"><div id="track"><div id="hsticky"></div></div></div>
            <div id="vscroll"><div id="neg"></div><div id="over"></div><div id="vspacer"></div></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    const hs = document.getElementById("hscroll");
                    const vs = document.getElementById("vscroll");
                    hs.scrollLeft = 100;
                    vs.scrollTop = 40;
                    const hx = Math.round(document.getElementById("hsticky").getBoundingClientRect().left);
                    const vy0 = vs.getBoundingClientRect().top;
                    const ny = Math.round(document.getElementById("neg").getBoundingClientRect().top - vy0);
                    const oy = Math.round(document.getElementById("over").getBoundingClientRect().top - vy0);
                    document.getElementById("out").textContent = [hx, ny, oy].join(",");
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        snap(&mut host);
        let _ = render_frame(&mut host);
        // hsticky sticks at left:10; neg sticks at top:-5; over favors top:15 over bottom:50
        assert_eq!(text_of(&mut host, "out"), "10,-5,15");
    }

    #[test]
    fn sticky_inside_multicol_fragmentation_clamps_to_column_fragment() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #scroller { width: 260px; height: 80px; overflow: auto; }
            #mc { column-count: 2; column-gap: 20px; column-fill: auto; width: 220px; height: 120px; }
            #head { position: sticky; top: 0; height: 20px; background: #00aa00; }
            .blk { height: 100px; }
            #after { height: 300px; }
        </style></head><body>
            <div id="scroller">
                <div id="mc">
                    <div id="head"></div>
                    <div class="blk"></div>
                    <div class="blk"></div>
                </div>
                <div id="after"></div>
            </div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                const sc = document.getElementById("scroller");
                const hd = document.getElementById("head");
                document.getElementById("snap").addEventListener("click", () => {
                    sc.scrollTop = 50;
                    const y50 = Math.round(hd.getBoundingClientRect().top);
                    sc.scrollTop = 110;
                    const y110 = Math.round(hd.getBoundingClientRect().top);
                    document.getElementById("out").textContent = y50 + "," + y110;
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        snap(&mut host);
        let _ = render_frame(&mut host);
        // at scroll offset 50, #head sticks at 0; at 110, column bottom is 120-110=10 so 20px #head clamps to -10
        assert_eq!(text_of(&mut host, "out"), "0,-10");
    }

    #[test]
    fn subgrid_row_baseline_aligns_across_parent_and_nested_subgrid() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #grid {
                display: grid;
                grid-template-columns: 120px 120px;
                grid-template-rows: auto;
                align-items: baseline;
                width: 240px;
            }
            #direct { font-size: 32px; line-height: 40px; }
            #sub {
                display: grid;
                grid-template-rows: subgrid;
                align-items: baseline;
                padding-top: 8px;
            }
            #subitem { font-size: 14px; line-height: 20px; padding-bottom: 30px; }
        </style></head><body>
            <div id="grid">
                <div id="direct">Ag</div>
                <div id="sub"><div id="subitem">Ag</div></div>
            </div>
            <div id="out"></div>
            <script>
                const g = document.getElementById("grid").getBoundingClientRect();
                const d = document.getElementById("direct").getBoundingClientRect();
                const s = document.getElementById("subitem").getBoundingClientRect();
                document.getElementById("out").textContent = [
                    Math.round(d.top),
                    Math.round(s.top),
                    Math.round(s.bottom),
                    Math.round(g.height)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        let vals: Vec<i32> = text_of(&mut host, "out")
            .split(',')
            .map(|s| s.parse::<i32>().expect("int"))
            .collect();
        // #subitem must be pushed down below #sub's 8px padding to share #direct's 32px baseline,
        // and the auto row height must grow to contain #subitem's bottom without overflow
        assert_eq!(vals[0], 0);
        assert!(
            vals[1] > 10,
            "subitem should shift down to match 32px baseline: {vals:?}"
        );
        assert!(
            vals[3] >= vals[2],
            "grid auto row should expand for baseline shim (height {} >= bottom {}): {vals:?}",
            vals[3],
            vals[2]
        );
    }

    #[test]
    fn inline_grid_and_inline_flex_export_first_baseline_to_line_box() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { font-size: 16px; line-height: 20px; }
            #ig { display: inline-grid; grid-template-columns: auto; padding-top: 24px; }
            #ifx { display: inline-flex; align-items: baseline; padding-top: 12px; }
            .big { font-size: 32px; line-height: 36px; }
        </style></head><body>
            <div id="line">
                <span id="txt">Hi</span><span id="ig"><span id="ig_c">Hi</span></span><span id="ifx"><span id="ifx_a">Hi</span><span class="big">Hi</span></span>
            </div>
            <div id="out"></div>
            <script>
                const t = id => Math.round(document.getElementById(id).getBoundingClientRect().top);
                document.getElementById("out").textContent = [
                    t("txt"), t("ig_c"), t("ifx_a")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        let vals: Vec<i32> = text_of(&mut host, "out")
            .split(',')
            .map(|s| s.parse::<i32>().expect("int"))
            .collect();
        // #txt, #ig_c (inside inline-grid with 24px padding-top), and #ifx_a (baseline-aligned in inline-flex)
        // all share the same line baseline so their 16px text tops match within 2px
        assert!(
            (vals[0] - vals[1]).abs() <= 2 && (vals[0] - vals[2]).abs() <= 2,
            "inline-grid and inline-flex text baselines should align with sibling text: {vals:?}"
        );
    }

    #[test]
    fn flex_row_baseline_shim_expands_line_cross_size_without_overflow() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #row { display: flex; align-items: baseline; width: 240px; }
            #a { font-size: 36px; line-height: 40px; }
            #b { font-size: 12px; line-height: 16px; padding-bottom: 34px; }
        </style></head><body>
            <div id="row"><div id="a">Ag</div><div id="b">Ag</div></div>
            <div id="out"></div>
            <script>
                const r = document.getElementById("row").getBoundingClientRect();
                const b = document.getElementById("b").getBoundingClientRect();
                document.getElementById("out").textContent = [
                    Math.round(b.top), Math.round(b.bottom), Math.round(r.height)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        let vals: Vec<i32> = text_of(&mut host, "out")
            .split(',')
            .map(|s| s.parse::<i32>().expect("int"))
            .collect();
        // #b is 50px tall and shifted down by >15px so its bottom exceeds 65px; #row must expand to fit it
        assert!(vals[0] > 12, "b should shift down to baseline: {vals:?}");
        assert!(
            vals[2] >= vals[1],
            "flex container height {} must contain shifted baseline item bottom {}: {vals:?}",
            vals[2],
            vals[1]
        );
    }
}

mod backdrop_filter_and_compositing_polish {
    use super::*;

    #[test]
    fn backdrop_filter_respects_clip_path_polygon_and_circle() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #000000; }
            #glass {
                position: absolute; left: 20px; top: 20px;
                width: 100px; height: 100px;
                backdrop-filter: invert(1);
                clip-path: circle(30px at 50px 50px);
            }
        </style></head><body>
            <div id="glass"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // inside circle (70,70): black inverted -> white; inside box corner (25,25) outside circle: stays black
        assert_eq!(&pixel_at(&canvas, 70, 70)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 25, 25)[..3], &[0, 0, 0]);
    }

    #[test]
    fn backdrop_filter_on_transformed_element_translates_and_rotates() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #bg { position: absolute; left: 100px; top: 20px; width: 80px; height: 80px; background: #ff0000; }
            #moved {
                position: absolute; left: 20px; top: 20px; width: 60px; height: 60px;
                transform: translate(90px, 10px);
                backdrop-filter: invert(1);
            }
        </style></head><body>
            <div id="bg"></div>
            <div id="moved"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // untransformed position (40, 40) stays white
        assert_eq!(&pixel_at(&canvas, 40, 40)[..3], &[255, 255, 255]);
        // transformed position (110..170, 30..90) inverts red (#ff0000) -> cyan (#00ffff)
        let p = pixel_at(&canvas, 140, 60);
        assert!(
            p[0] < 10 && p[1] > 245 && p[2] > 245,
            "transformed backdrop invert: {p:?}"
        );
    }

    #[test]
    fn backdrop_filter_combined_with_mix_blend_mode_and_opacity() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ff0000; }
            #blend {
                position: absolute; left: 20px; top: 20px; width: 60px; height: 60px;
                backdrop-filter: invert(1);
                mix-blend-mode: multiply;
            }
            #fade {
                position: absolute; left: 120px; top: 20px; width: 60px; height: 60px;
                backdrop-filter: invert(1);
                opacity: 0.5;
            }
        </style></head><body>
            <div id="blend"></div>
            <div id="fade"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // invert(red) = cyan (0,255,255); multiply(cyan, red) = black (0,0,0)
        assert_eq!(&pixel_at(&canvas, 50, 50)[..3], &[0, 0, 0]);
        // invert(red) = cyan at opacity 0.5 over red => ~(128, 128, 128)
        let f = pixel_at(&canvas, 150, 50);
        assert!(
            f[0] > 110 && f[0] < 145 && f[1] > 110 && f[1] < 145 && f[2] > 110 && f[2] < 145,
            "backdrop-filter + opacity 0.5: {f:?}"
        );
    }

    #[test]
    fn backdrop_filter_combined_with_own_filter() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ff0000; }
            #both {
                position: absolute; left: 20px; top: 20px; width: 60px; height: 60px;
                backdrop-filter: invert(1);
                filter: invert(1);
            }
        </style></head><body>
            <div id="both"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // backdrop-filter inverts red -> cyan, then own filter inverts cyan -> red
        let p = pixel_at(&canvas, 50, 50);
        assert!(
            p[0] > 245 && p[1] < 10 && p[2] < 10,
            "double invert via backdrop+own filter: {p:?}"
        );
    }

    #[test]
    fn backdrop_root_isolation_for_opacity_clip_path_and_mix_blend_mode() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #0000ff; }
            .wrap { position: absolute; top: 20px; width: 60px; height: 60px; }
            #plain { left: 10px; z-index: 2; }
            #op { left: 90px; opacity: 0.95; }
            #cp { left: 170px; clip-path: inset(0px); }
            .child { width: 60px; height: 60px; backdrop-filter: invert(1); }
        </style></head><body>
            <div id="plain" class="wrap"><div class="child"></div></div>
            <div id="op" class="wrap"><div class="child"></div></div>
            <div id="cp" class="wrap"><div class="child"></div></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // plain z-index stacking context does not establish a backdrop root => inverts blue to yellow
        let p_plain = pixel_at(&canvas, 40, 50);
        assert!(
            p_plain[0] > 245 && p_plain[1] > 245 && p_plain[2] < 10,
            "plain wrapper should invert blue to yellow: {p_plain:?}"
        );
        // opacity < 1 and clip-path establish backdrop roots => child reads empty transparent layer, leaving blue body
        let p_op = pixel_at(&canvas, 120, 50);
        let p_cp = pixel_at(&canvas, 200, 50);
        assert!(
            p_op[2] > 240 && p_op[0] < 15,
            "opacity backdrop root isolates blue: {p_op:?}"
        );
        assert!(
            p_cp[2] > 240 && p_cp[0] < 15,
            "clip-path backdrop root isolates blue: {p_cp:?}"
        );
    }

    #[test]
    fn backdrop_filter_nested_descendant_sees_parent_backdrop_root() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ff0000; }
            #parent {
                position: absolute; left: 20px; top: 20px; width: 100px; height: 100px;
                backdrop-filter: invert(1);
            }
            #child {
                position: absolute; left: 20px; top: 20px; width: 60px; height: 60px;
                backdrop-filter: invert(1);
            }
        </style></head><body>
            <div id="parent"><div id="child"></div></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // parent rim (30, 30) inverts red -> cyan
        let rim = pixel_at(&canvas, 30, 30);
        assert!(
            rim[0] < 10 && rim[1] > 245 && rim[2] > 245,
            "parent backdrop rim: {rim:?}"
        );
        // child center (70, 70) reads parent's filtered cyan backdrop and inverts it back to red
        let inner = pixel_at(&canvas, 70, 70);
        assert!(
            inner[0] > 245 && inner[1] < 10 && inner[2] < 10,
            "nested backdrop double invert: {inner:?}"
        );
    }
}

mod css_color_5_and_gamut_mapping {
    use super::*;
    use ceri_engine::Color;

    fn render_swatch_bg(css_color: &str) -> [u8; 4] {
        let html = format!(
            "<!doctype html><html><head><style>* {{ margin: 0; padding: 0; }} \
             body {{ background: #ffffff; color: #00aa44; }} \
             #sw {{ width: 40px; height: 40px; background-color: {css_color}; }}</style></head>\
             <body><div id='sw'></div></body></html>"
        );
        let mut host = open_host(
            &html,
            Size {
                width: 60.0,
                height: 60.0,
            },
        );
        let canvas = render_frame(&mut host);
        pixel_at(&canvas, 20, 20)
    }

    #[test]
    fn color_mix_rectangular_and_polar_spaces_with_hue_arcs() {
        let srgb = Color::parse("color-mix(in srgb, #ff0000, #0000ff)").expect("srgb mix");
        assert_eq!(srgb, Color::opaque(128, 0, 128));

        let srgb_lin =
            Color::parse("color-mix(in srgb-linear, #ff0000, #0000ff)").expect("srgb-linear mix");
        assert!(srgb_lin.red > 170 && srgb_lin.blue > 170 && srgb_lin.green == 0);

        // hsl shorter arc from red (0deg) to blue (240deg) goes through magenta (300deg)
        let hsl_short =
            Color::parse("color-mix(in hsl shorter hue, red, blue)").expect("hsl shorter");
        assert!(hsl_short.red > 220 && hsl_short.blue > 220 && hsl_short.green < 20);

        // hsl longer arc from red (0deg) to blue (240deg) goes through green (120deg)
        let hsl_long = Color::parse("color-mix(in hsl longer hue, red, blue)").expect("hsl longer");
        assert!(
            hsl_long.green > 220 && hsl_long.red < 20 && hsl_long.blue < 20,
            "hsl longer hue should pass through green, got {hsl_long:?}"
        );

        // increasing hue 0->240 passes through 120 (green); decreasing 0->240 passes through 300 (magenta)
        let hsl_inc = Color::parse("color-mix(in hsl increasing hue, red, blue)").expect("hsl inc");
        let hsl_dec = Color::parse("color-mix(in hsl decreasing hue, red, blue)").expect("hsl dec");
        assert!(hsl_inc.green > 220 && hsl_inc.red < 20);
        assert!(hsl_dec.red > 220 && hsl_dec.blue > 220 && hsl_dec.green < 20);

        // hwb longer hue also crosses green
        let hwb_long = Color::parse("color-mix(in hwb longer hue, red, blue)").expect("hwb longer");
        assert!(hwb_long.green > 220 && hwb_long.red < 20);

        // oklch shorter vs longer hue produce distinct perceptual midpoints
        let ok_short =
            Color::parse("color-mix(in oklch shorter hue, red, blue)").expect("oklch shorter");
        let ok_long =
            Color::parse("color-mix(in oklch longer hue, red, blue)").expect("oklch longer");
        assert!(ok_short.red > 120 && ok_short.blue > 120 && ok_short.green < 80);
        assert!(
            ok_long.green > ok_short.green + 80,
            "oklch longer hue should pass through green-cyan: short={ok_short:?} long={ok_long:?}"
        );

        // rectangular spaces reject hue interpolation keywords
        assert!(Color::parse("color-mix(in srgb longer hue, red, blue)").is_none());
        assert!(Color::parse("color-mix(in oklab shorter hue, red, blue)").is_none());
        assert!(Color::parse("color-mix(in lab increasing hue, red, blue)").is_none());
    }

    #[test]
    fn color_mix_percentage_normalization_alpha_scaling_and_calc() {
        // sum < 100% normalizes proportions and scales alpha by the sum
        let sub = Color::parse("color-mix(in srgb, red 20%, blue 20%)").expect("sub 100%");
        assert_eq!(sub.red, 128);
        assert_eq!(sub.green, 0);
        assert_eq!(sub.blue, 128);
        assert!(
            (i16::from(sub.alpha) - 102).abs() <= 1,
            "alpha={}",
            sub.alpha
        );

        // sum > 100% normalizes proportionally with full alpha
        let over = Color::parse("color-mix(in srgb, red 60%, blue 60%)").expect("over 100%");
        assert_eq!(over, Color::opaque(128, 0, 128));

        // percentage can precede the color and use calc()
        let rev = Color::parse("color-mix(in srgb, 25% red, white)").expect("leading pct");
        assert_eq!(rev, Color::opaque(255, 191, 191));
        let calced =
            Color::parse("color-mix(in srgb, red calc(10% + 15%), white)").expect("calc pct");
        assert_eq!(calced, Color::opaque(255, 191, 191));

        // both 0% or out-of-range percentages are invalid
        assert!(Color::parse("color-mix(in srgb, red 0%, blue 0%)").is_none());
        assert!(Color::parse("color-mix(in srgb, red -10%, blue)").is_none());
        assert!(Color::parse("color-mix(in srgb, red 110%, blue)").is_none());
    }

    #[test]
    fn color_mix_missing_none_and_powerless_hue_carryforward() {
        // white has powerless hue in oklch, so mixing with red keeps red's hue
        let pink = Color::parse("color-mix(in oklch, white, red)").expect("white+red");
        assert!(pink.red > 230 && pink.green > 100 && pink.blue > 100);

        // explicit none hue borrows the partner hue
        let borrowed = Color::parse("color-mix(in hsl, hsl(none 100% 50%), hsl(120 100% 50%))")
            .expect("none hue");
        assert_eq!(borrowed, Color::opaque(0, 255, 0));

        // nested color-mix and currentcolor resolve inside paint
        let p = render_swatch_bg(
            "color-mix(in srgb, color-mix(in srgb, currentColor 50%, #ff0000), #000000 0%)",
        );
        assert!(
            p[0] > 115 && p[1] > 75 && p[2] > 25,
            "nested currentColor mix: {p:?}"
        );
    }

    #[test]
    fn wide_gamut_oklch_oklab_lab_lch_and_color_fn_gamut_mapping() {
        // in-gamut oklch/oklab/lab/lch match reference srgb closely
        let ok = Color::parse("oklch(70% 0.1 200)").expect("oklch");
        assert!((i16::from(ok.red) - 64).abs() <= 2 && (i16::from(ok.green) - 177).abs() <= 2);

        let lab = Color::parse("lab(50 40 -20)").expect("lab");
        assert!((i16::from(lab.red) - 171).abs() <= 2 && (i16::from(lab.green) - 90).abs() <= 2);

        let lch = Color::parse("lch(60 50 120)").expect("lch");
        assert!((i16::from(lch.red) - 118).abs() <= 2 && (i16::from(lch.green) - 156).abs() <= 2);

        let oklab = Color::parse("oklab(0.6 0.1 -0.1)").expect("oklab");
        assert!(
            (i16::from(oklab.red) - 159).abs() <= 2 && (i16::from(oklab.blue) - 186).abs() <= 2
        );

        // out-of-gamut high-chroma oklch(90% 0.4 140) must gamut-map via chroma reduction,
        // preserving high lightness rather than raw-clipping to dark (0, 255, 0)
        let mapped = Color::parse("oklch(90% 0.4 140)").expect("gamut mapped oklch");
        assert!(
            mapped.green > 235 && mapped.red > 80 && mapped.blue > 40,
            "oklch chroma-reduction GMA should preserve 90% lightness, got {mapped:?}"
        );

        // display-p3, rec2020, a98-rgb, prophoto-rgb color() functions parse and gamut map
        let p3_red = Color::parse("color(display-p3 1 0 0)").expect("display-p3 red");
        assert!(p3_red.red > 230 && p3_red.green < 80 && p3_red.blue < 80);
        let p3_gray = Color::parse("color(display-p3 0.4 0.4 0.4)").expect("display-p3 gray");
        assert_eq!(p3_gray, Color::opaque(102, 102, 102));
        assert!(Color::parse("color(a98-rgb 0.2 0.6 0.4)").is_some());
        assert!(Color::parse("color(prophoto-rgb 0.5 0.5 0.5)").is_some());
        assert!(Color::parse("color(rec2020 0.5 0.5 0.5)").is_some());
        assert!(Color::parse("color(xyz-d65 0.4 0.4 0.4)").is_some());
        assert!(Color::parse("color(xyz-d50 0.4 0.4 0.4)").is_some());
    }

    #[test]
    fn relative_color_syntax_rgb_and_hsl_with_calc_and_alpha() {
        // rgb channel scaling with calc()
        let dark = Color::parse("rgb(from #ff6432 calc(r * 0.5) calc(g * 0.5) calc(b * 0.5))")
            .expect("rgb rcs");
        assert_eq!(dark, Color::opaque(128, 50, 25));

        // explicit / alpha overrides origin alpha; omitted / alpha preserves origin alpha
        let half = Color::parse("rgb(from #336699 r g b / 50%)").expect("rgb rcs alpha");
        assert_eq!(half, Color::rgba(0x33, 0x66, 0x99, 128));
        let keep_alpha =
            Color::parse("rgb(from rgb(255 0 0 / 0.4) g r b)").expect("preserve origin alpha");
        assert!((i16::from(keep_alpha.alpha) - 102).abs() <= 1);
        assert_eq!(
            (keep_alpha.red, keep_alpha.green, keep_alpha.blue),
            (0, 255, 0)
        );

        // alpha keyword inside calc()
        let scaled_alpha = Color::parse("rgb(from rgb(0 0 255 / 0.8) r g b / calc(alpha * 0.5))")
            .expect("calc alpha");
        assert!((i16::from(scaled_alpha.alpha) - 102).abs() <= 1 && scaled_alpha.blue == 255);

        // hsl hue rotation and saturation/lightness shift
        let rot = Color::parse("hsl(from red calc(h + 120) s l)").expect("hsl +120");
        assert_eq!(rot, Color::opaque(0, 255, 0));
        let rot_turn =
            Color::parse("hsl(from red calc(h * 1deg + 0.5turn) s l)").expect("hsl +0.5turn");
        assert_eq!(rot_turn, Color::opaque(0, 255, 255));
        let shifted = Color::parse("hsl(from hsl(200 40% 50%) h calc(s + 20) calc(l - 10))")
            .expect("hsl shift");
        let expected = Color::parse("hsl(200 60% 40%)").expect("hsl expected");
        assert_eq!(shifted, expected);
        // the channels are numbers, which add up with no angle or percentage
        for mixed in ["calc(h + 0.5turn) s l", "h calc(s + 20%) l"] {
            assert!(Color::parse(&format!("hsl(from red {mixed})")).is_none());
        }

        // hwb relative color
        let hwb_rot = Color::parse("hwb(from red calc(h + 240) w b)").expect("hwb +240");
        assert_eq!(hwb_rot, Color::opaque(0, 0, 255));
    }

    #[test]
    fn relative_color_syntax_oklch_oklab_lab_lch_and_nesting() {
        // oklch lightness override and complementary hue rotation
        let lighter = Color::parse("oklch(from #336699 0.8 c h)").expect("oklch L=0.8");
        let base = Color::parse("#336699").expect("base");
        assert!(
            u16::from(lighter.red) + u16::from(lighter.green) + u16::from(lighter.blue)
                > u16::from(base.red) + u16::from(base.green) + u16::from(base.blue) + 180,
            "oklch 0.8 L should lighten #336699: base={base:?} lighter={lighter:?}"
        );

        let comp = Color::parse("oklch(from firebrick l c calc(h + 180))").expect("oklch comp");
        assert!(
            comp.green > comp.red && comp.blue > comp.red,
            "complement of red: {comp:?}"
        );

        // oklab lightness bump
        let ok_bump = Color::parse("oklab(from rebeccapurple calc(l + 0.15) a b)").expect("oklab");
        let orig = Color::parse("rebeccapurple").expect("rebeccapurple");
        assert!(ok_bump.red > orig.red && ok_bump.blue > orig.blue);

        // lab and lch relative syntax
        let lab_rel = Color::parse("lab(from #4080c0 calc(l + 15) a b)").expect("lab rcs");
        assert!(lab_rel.blue > 0xc0);
        let lch_rel = Color::parse("lch(from red l 0 h)").expect("lch achromatic");
        assert!((i16::from(lch_rel.red) - i16::from(lch_rel.green)).abs() <= 2);
        assert!((i16::from(lch_rel.green) - i16::from(lch_rel.blue)).abs() <= 2);

        // color(from ... display-p3 ...) and nested relative syntax
        let p3_rel = Color::parse("color(from #00ff00 display-p3 r g b)").expect("p3 rcs");
        assert!(p3_rel.green > 245 && p3_rel.red < 10 && p3_rel.blue < 10);
        let nested =
            Color::parse("rgb(from oklch(from red l c calc(h + 120)) r g b)").expect("nested rcs");
        assert!(nested.green > nested.red);

        // currentcolor as origin color in relative syntax
        let sw = render_swatch_bg("rgb(from currentColor b g r)");
        assert_eq!(&sw[..3], &[0x44, 0xaa, 0x00]);

        // wrong channel name for space must be rejected
        assert!(Color::parse("oklch(from red r c h)").is_none());
        assert!(Color::parse("rgb(from red h g b)").is_none());
        assert!(Color::parse("hsl(from red r s l)").is_none());
    }

    #[test]
    fn css_color_4_gradients_in_oklch_oklab_and_hsl_longer_hue() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            .bar { width: 200px; height: 40px; }
            #srgb { background: linear-gradient(90deg in srgb, #ff0000, #0000ff); }
            #hsl_long { background: linear-gradient(90deg in hsl longer hue, #ff0000, #0000ff); }
            #oklch_long { background: linear-gradient(in oklch longer hue to right, #ff0000, #0000ff); }
            #rad_oklab { background: radial-gradient(circle in oklab, #ff0000, #00ff00); }
        </style></head><body>
            <div id="srgb" class="bar"></div>
            <div id="hsl_long" class="bar"></div>
            <div id="oklch_long" class="bar"></div>
            <div id="rad_oklab" class="bar"></div>
        </body></html>"#;

        let mut host = open_host(
            html,
            Size {
                width: 200.0,
                height: 180.0,
            },
        );
        let canvas = render_frame(&mut host);
        let mid_srgb = pixel_at(&canvas, 100, 20);
        let mid_hsl = pixel_at(&canvas, 100, 60);
        let mid_oklch = pixel_at(&canvas, 100, 100);
        let mid_rad = pixel_at(&canvas, 100, 140);

        assert!(mid_srgb[0] > 110 && mid_srgb[2] > 110 && mid_srgb[1] < 10);
        assert!(
            mid_hsl[1] > 210 && mid_hsl[0] < 30 && mid_hsl[2] < 30,
            "hsl longer hue gradient midpoint should be green: {mid_hsl:?}"
        );
        assert!(
            mid_oklch[1] > 125 && mid_oklch[0] < 20 && mid_oklch[2] < 60,
            "oklch longer hue gradient midpoint should traverse green: {mid_oklch:?}"
        );
        // radial center is pure red
        assert!(
            mid_rad[0] > 230 && mid_rad[1] < 30,
            "radial center: {mid_rad:?}"
        );
    }

    #[test]
    fn css_color_5_wide_gamut_transition_interpolates_in_oklab() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            #box {
                width: 80px; height: 80px;
                background-color: oklch(0.6279 0.2577 29.23);
                transition: background-color 200ms linear;
            }
            #box.blue { background-color: oklch(0.4520 0.3132 264.05); }
        </style></head><body><div id="box"></div></body></html>"#;

        let mut host = open_host(
            html,
            Size {
                width: 100.0,
                height: 100.0,
            },
        );
        let _ = render_frame(&mut host);
        set_attr(&mut host, "box", "class", "blue");
        host.input(InputEvent::AdvanceTime(1)).expect("sample");
        host.input(InputEvent::AdvanceTime(100)).expect("mid");
        let canvas = render_frame(&mut host);
        let mid = pixel_at(&canvas, 40, 40);
        // oklab midpoint between red and blue has non-zero green (~83), unlike srgb (128, 0, 128)
        assert!(
            mid[1] > 50 && mid[0] > 100 && mid[2] > 120,
            "oklch transition should interpolate in oklab (green > 50), got {mid:?}"
        );
    }

    #[test]
    fn css_color_5_works_in_borders_svg_and_css_supports() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            #b {
                width: 40px; height: 40px;
                border: 10px solid color-mix(in hsl longer hue, red, blue);
                background: white;
            }
        </style></head><body>
            <div id="b"></div>
            <svg width="40" height="40">
                <rect width="40" height="40" fill="hsl(from red calc(h + 240) s l)" />
            </svg>
            <div id="out"></div>
            <script>
                const ok = [
                    CSS.supports("color", "color-mix(in hsl longer hue, red, blue)"),
                    CSS.supports("color", "oklch(from #336699 0.8 c h)"),
                    CSS.supports("color", "rgb(from red calc(r * 0.5) g b / 50%)"),
                    CSS.supports("color", "color(display-p3 1 0.5 0)"),
                    CSS.supports("background-image", "linear-gradient(in oklch longer hue, red, blue)"),
                    !CSS.supports("color", "oklch(from red r c h)"),
                    !CSS.supports("color", "color-mix(in srgb longer hue, red, blue)")
                ];
                document.getElementById("out").textContent = ok.every(Boolean) ? "PASS" : JSON.stringify(ok);
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "PASS");
        // border at (5, 20) is hsl longer-hue red+blue = green
        let border_px = pixel_at(&canvas, 5, 20);
        assert!(
            border_px[1] > 220 && border_px[0] < 20,
            "border color-mix: {border_px:?}"
        );
        // svg rect below 60px box is hsl(from red +240) = blue
        let svg_px = pixel_at(&canvas, 20, 75);
        assert!(
            svg_px[2] > 220 && svg_px[0] < 20,
            "svg rcs fill: {svg_px:?}"
        );
    }

    #[test]
    fn mix_blend_mode_plus_lighter_additive_compositing() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #iso { position: relative; width: 100px; height: 100px; isolation: isolate; }
            #a, #b { position: absolute; inset: 0; mix-blend-mode: plus-lighter; }
            #a { background: #ff0000; opacity: 0.5; }
            #b { background: #ff0000; opacity: 0.5; }
        </style></head><body><div id="iso"><div id="a"></div><div id="b"></div></div></body></html>"#;

        let mut host = open_host(
            html,
            Size {
                width: 120.0,
                height: 120.0,
            },
        );
        let canvas = render_frame(&mut host);
        let p = pixel_at(&canvas, 50, 50);
        // 0.5 red + 0.5 red under plus-lighter inside isolated group yields opaque red (no white bleed)
        assert!(
            p[0] > 250 && p[1] < 5 && p[2] < 5,
            "plus-lighter 50%+50% red should be solid red, got {p:?}"
        );
    }

    #[test]
    fn color_mix_with_display_p3_and_nested_relative_colors() {
        let mixed = Color::parse(
            "color-mix(in display-p3, rgb(from #ff0000 r g b), oklch(from #0000ff l c h))",
        )
        .expect("p3 nested rcs mix");
        assert!(mixed.red > 110 && mixed.blue > 110 && mixed.green < 40);

        let achromatic = Color::parse("color-mix(in oklch, oklch(0.8 0 none), oklch(0.4 0 none))")
            .expect("achromatic mix");
        assert!((i16::from(achromatic.red) - i16::from(achromatic.green)).abs() <= 1);
        assert!((i16::from(achromatic.green) - i16::from(achromatic.blue)).abs() <= 1);
    }

    #[test]
    fn relative_color_calc_math_functions_min_max_clamp_abs() {
        let clamped =
            Color::parse("rgb(from #ff0000 clamp(0, calc(r - 155), 255) max(20, g) min(50, 200))")
                .expect("rgb clamp/min/max");
        assert_eq!(clamped, Color::opaque(100, 20, 50));

        // inverted clamp bounds resolve to min per css values 4 instead of panicking
        let inverted =
            Color::parse("rgb(from #ff0000 clamp(120, r, 40) g b)").expect("inverted clamp");
        assert_eq!(inverted, Color::opaque(120, 0, 0));

        // extreme chroma terminates cleanly without overflow or infinite loop
        assert!(Color::parse("oklch(0.5 1e50 140)").is_some());
        assert!(Color::parse("oklch(0.5 1e300 140)").is_some());

        // excessive math nesting is rejected cleanly without stack overflow
        let deep = format!(
            "rgb(from red calc({}1{}) g b)",
            "(".repeat(100),
            ")".repeat(100)
        );
        assert!(Color::parse(&deep).is_none());

        let abs_ok = Color::parse("oklab(from oklab(0.6 -0.1 0.1) l abs(a) b)").expect("abs(a)");
        let direct = Color::parse("oklab(0.6 0.1 0.1)").expect("direct oklab");
        assert_eq!(abs_ok, direct);
    }
}

mod css_view_transitions_level_1 {
    use super::*;

    fn find_box_tag(
        root: &ceri_engine::LayoutDocument,
        tag: &str,
    ) -> Option<(f32, f32, f32, f32, f32)> {
        let mut stack = vec![&root.root];
        while let Some(b) = stack.pop() {
            if b.tag == tag {
                return Some((b.rect.x, b.rect.y, b.rect.width, b.rect.height, b.opacity));
            }
            for child in b.children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    #[test]
    fn view_transition_name_supports_and_pseudo_selector_validation() {
        let html = r#"<!doctype html><html><head><style>
            #card { view-transition-name: hero-card; }
            ::view-transition { pointer-events: none; }
            ::view-transition-group(*) { animation-duration: 300ms; }
            ::view-transition-group(hero-card) { animation-duration: 500ms; }
            ::view-transition-image-pair(hero-card) { isolation: isolate; }
            ::view-transition-old(hero-card):only-child { opacity: 0.5; }
            ::view-transition-new(hero-card):only-child { opacity: 0.8; }
        </style></head><body>
            <div id="card"></div>
            <div id="out"></div>
            <script>
                const checks = [
                    CSS.supports("view-transition-name", "none"),
                    CSS.supports("view-transition-name", "hero-card"),
                    !CSS.supports("view-transition-name", "123bad"),
                    !CSS.supports("view-transition-name", "two words"),
                    CSS.supports("selector(::view-transition)"),
                    CSS.supports("selector(::view-transition-group(*))"),
                    CSS.supports("selector(::view-transition-group(hero))"),
                    CSS.supports("selector(::view-transition-image-pair(*))"),
                    CSS.supports("selector(::view-transition-old(hero))"),
                    CSS.supports("selector(::view-transition-new(hero):only-child)"),
                    !CSS.supports("selector(::view-transition(foo))"),
                    !CSS.supports("selector(::view-transition-group(none))"),
                    !CSS.supports("selector(::view-transition-group())")
                ];
                document.getElementById("out").textContent = checks.every(Boolean) ? "PASS" : JSON.stringify(checks);
            </script>
        </body></html>"#;

        assert_script_pass(html);
    }

    #[test]
    fn view_transition_pseudo_specificity_wildcard_zero_vs_named() {
        let css = r#"
            :root { view-transition-name: none; }
            * { margin: 0; padding: 0; }
            #hero { position: absolute; left: 0; top: 0; width: 40px; height: 40px; background: #ff0000; view-transition-name: hero; }
            ::view-transition-group(hero) { animation-duration: 400ms; animation-timing-function: linear; }
            ::view-transition-group(*) { animation-duration: 100ms; animation-timing-function: linear; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='hero'></div></body></html>").expect("doc");
        let vp = Size {
            width: 200.0,
            height: 100.0,
        };

        let old_layout = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false);
        doc.start_view_transition(0);
        let old_snaps = old_layout.capture_view_transition_snapshots().expect("old");
        doc.capture_view_transition_old(old_snaps)
            .expect("capture old");

        let hero = doc.find_element_by_id("hero").expect("hero");
        doc.set_style_property(hero, "left", "100px".to_string());
        let new_layout = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false);
        let new_snaps = new_layout.capture_view_transition_snapshots().expect("new");
        doc.activate_view_transition(new_snaps, 0)
            .expect("activate");

        // at t=200ms, named (400ms) beats later wildcard (100ms) so hero is halfway at x=50, not x=100
        let mid = LayoutDocument::layout_at(&doc, &sheet, vp, 200, false);
        let (x, _, _, _, _) = find_box_tag(&mid, "::view-transition-group(hero)").expect("group");
        assert!(
            (x - 50.0).abs() < 1.5,
            "named ::view-transition-group(hero) (0,0,1) must beat later wildcard (*) (0,0,0), got x={x}"
        );
    }

    #[test]
    fn view_transition_snapshot_state_machine_lifecycle_and_skip() {
        let sheet = Stylesheet::parse(":root { view-transition-name: root; }").expect("sheet");
        let mut doc = Document::parse("<html><body><div>hello</div></body></html>").expect("doc");
        let vp = Size {
            width: 120.0,
            height: 80.0,
        };
        assert_eq!(doc.view_transition_phase_name(), "idle");

        doc.start_view_transition(100);
        assert_eq!(doc.view_transition_phase_name(), "capturing-old");
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.capture_view_transition_old(old).expect("capture old");
        assert_eq!(doc.view_transition_phase_name(), "updating-dom");

        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition(new, 100).expect("activate");
        assert_eq!(doc.view_transition_phase_name(), "animating");
        assert!(doc.has_active_view_transition());
        assert_eq!(doc.view_transition_group_names(), vec!["root".to_string()]);

        assert!(doc.advance_view_transition(200, 250));
        assert_eq!(doc.view_transition_phase_name(), "animating");
        assert!(!doc.advance_view_transition(350, 250));
        assert_eq!(doc.view_transition_phase_name(), "finished");
        assert!(!doc.has_active_view_transition());

        doc.start_view_transition(400);
        doc.skip_view_transition();
        assert_eq!(doc.view_transition_phase_name(), "skipped");
        assert!(doc.view_transition_group_names().is_empty());
    }

    #[test]
    fn view_transition_duplicate_name_aborts_and_skips_transition() {
        let css = ".dup { width: 30px; height: 30px; view-transition-name: card; }";
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc = Document::parse(
            "<html><body><div class='dup'></div><div class='dup'></div></body></html>",
        )
        .expect("doc");
        let vp = Size {
            width: 100.0,
            height: 100.0,
        };
        let lay = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false);
        assert_eq!(
            lay.capture_view_transition_snapshots().unwrap_err(),
            "duplicate view-transition-name"
        );

        // duplicate name during activation skips the active transition
        let ok_doc_css = ":root { view-transition-name: none; } #a, #b { width: 20px; height: 20px; } #a { view-transition-name: card; }";
        let ok_sheet = Stylesheet::parse(ok_doc_css).expect("sheet");
        doc = Document::parse("<html><body><div id='a'></div><div id='b'></div></body></html>")
            .expect("doc");
        doc.start_view_transition(0);
        let old = LayoutDocument::layout_at(&doc, &ok_sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("single card");
        doc.capture_view_transition_old(old).expect("old ok");
        let b = doc.find_element_by_id("b").expect("b");
        doc.set_style_property(b, "view-transition-name", "card".to_string());
        let dup = LayoutDocument::layout_at(&doc, &ok_sheet, vp, 0, false)
            .capture_view_transition_snapshots();
        assert_eq!(dup.unwrap_err(), "duplicate view-transition-name");
        doc.skip_view_transition();
        assert_eq!(doc.view_transition_phase_name(), "skipped");
    }

    #[test]
    fn view_transition_group_geometry_morph_and_crossfade_pixels() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            body { background: #ffffff; }
            #hero {
                position: absolute; left: 10px; top: 10px; width: 40px; height: 40px;
                background: #ff0000; view-transition-name: hero;
            }
            ::view-transition-group(hero) { animation-duration: 200ms; animation-timing-function: linear; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='hero'></div></body></html>").expect("doc");
        let vp = Size {
            width: 220.0,
            height: 120.0,
        };

        let old_layout = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false);
        doc.start_view_transition(0);
        let old_snaps = old_layout.capture_view_transition_snapshots().expect("old");
        doc.capture_view_transition_old(old_snaps)
            .expect("capture old");

        let hero = doc.find_element_by_id("hero").expect("hero");
        doc.set_style_property(hero, "left", "110px".to_string());
        doc.set_style_property(hero, "width", "80px".to_string());
        doc.set_style_property(hero, "height", "80px".to_string());
        doc.set_style_property(hero, "background", "#0000ff".to_string());

        let new_layout = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false);
        let new_snaps = new_layout.capture_view_transition_snapshots().expect("new");
        doc.activate_view_transition(new_snaps, 0)
            .expect("activate");

        // at t=100ms (50% linear), group rect is (60, 10, 60x60) and old red + new blue crossfade to purple
        let mid_layout = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false);
        let (x, y, w, h, _) =
            find_box_tag(&mid_layout, "::view-transition-group(hero)").expect("hero group");
        assert!((x - 60.0).abs() < 0.5 && (y - 10.0).abs() < 0.5);
        assert!((w - 60.0).abs() < 0.5 && (h - 60.0).abs() < 0.5);

        let canvas = mid_layout.paint();
        let center = pixel_at(&canvas, 90, 40);
        assert!(
            center[0] > 115
                && center[0] < 140
                && center[1] < 10
                && center[2] > 115
                && center[2] < 140,
            "mid cross-fade should be purple ~(128,0,128), got {center:?}"
        );
        // live #hero at x=160 (outside morphing 60..120) must be hidden while animating
        let live_spot = pixel_at(&canvas, 160, 40);
        assert_eq!(
            &live_spot[..3],
            &[255, 255, 255],
            "live #hero should be hidden during transition"
        );
    }

    #[test]
    fn view_transition_old_only_and_new_only_with_only_child_selector() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            #exit { position: absolute; left: 10px; top: 10px; width: 40px; height: 40px; background: #ff0000; view-transition-name: exit; }
            #enter { position: absolute; left: 80px; top: 10px; width: 40px; height: 40px; background: #00aa00; view-transition-name: enter; }
            ::view-transition-group(*) { animation-duration: 200ms; animation-timing-function: linear; }
            ::view-transition-old(exit):only-child { opacity: 0.5; }
            ::view-transition-new(enter):only-child { opacity: 0.8; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='exit'></div></body></html>").expect("doc");
        let vp = Size {
            width: 160.0,
            height: 80.0,
        };

        doc.start_view_transition(0);
        let old_snaps = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.capture_view_transition_old(old_snaps)
            .expect("capture old");

        let exit_el = doc.find_element_by_id("exit").expect("exit");
        doc.remove(exit_el);
        let body = doc.find_element_by_selector("body").expect("body");
        let enter_el = doc.create_element("div");
        doc.set_attribute(enter_el, "id", "enter".to_string());
        doc.append_child(body, enter_el).expect("append");

        let new_snaps = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition(new_snaps, 0)
            .expect("activate");

        let mid = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false);
        // exit has only old (0.5 * 0.5 = 0.25); enter has only new (0.8 * 0.5 = 0.40)
        let (_, _, _, _, exit_op) =
            find_box_tag(&mid, "::view-transition-old(exit)").expect("old exit");
        let (_, _, _, _, enter_op) =
            find_box_tag(&mid, "::view-transition-new(enter)").expect("new enter");
        assert!(find_box_tag(&mid, "::view-transition-new(exit)").is_none());
        assert!(find_box_tag(&mid, "::view-transition-old(enter)").is_none());
        assert!(
            (exit_op - 0.25).abs() < 0.02,
            "exit :only-child opacity={exit_op}"
        );
        assert!(
            (enter_op - 0.40).abs() < 0.02,
            "enter :only-child opacity={enter_op}"
        );
    }

    #[test]
    fn view_transition_custom_keyframes_and_reduced_motion() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            @keyframes custom-hold { from { opacity: 0.9; } to { opacity: 0.9; } }
            #hero { position: absolute; left: 0; top: 0; width: 40px; height: 40px; background: #ff0000; view-transition-name: hero; }
            ::view-transition-group(hero) { animation-duration: 200ms; animation-timing-function: linear; }
            ::view-transition-old(hero) { animation: custom-hold 200ms linear both; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='hero'></div></body></html>").expect("doc");
        let vp = Size {
            width: 200.0,
            height: 80.0,
        };

        doc.start_view_transition(0);
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.capture_view_transition_old(old).expect("old");
        let hero = doc.find_element_by_id("hero").expect("hero");
        doc.set_style_property(hero, "left", "100px".to_string());
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition(new, 0).expect("activate");

        let mid = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false);
        let (_, _, _, _, old_op) = find_box_tag(&mid, "::view-transition-old(hero)").expect("old");
        assert!(
            (old_op - 0.9).abs() < 0.02,
            "custom @keyframes should hold opacity 0.9, got {old_op}"
        );

        // reduced motion jumps group immediately to final rect at t=10ms
        let reduced = LayoutDocument::layout_at(&doc, &sheet, vp, 10, true);
        let (rx, _, _, _, _) =
            find_box_tag(&reduced, "::view-transition-group(hero)").expect("group");
        assert!(
            (rx - 100.0).abs() < 0.5,
            "reduced motion should snap to x=100, got {rx}"
        );
    }

    #[test]
    fn view_transition_overlay_paints_above_top_layer_and_pointer_passthrough() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            #btn { position: absolute; left: 10px; top: 10px; width: 60px; height: 60px; background: #00aa00; }
            #hero { position: absolute; left: 10px; top: 10px; width: 60px; height: 60px; background: #ff0000; view-transition-name: hero; }
            ::view-transition-group(hero) { animation-duration: 200ms; animation-timing-function: linear; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc = Document::parse(
            "<html><body><button id='btn'></button><div id='hero'></div></body></html>",
        )
        .expect("doc");
        let vp = Size {
            width: 120.0,
            height: 100.0,
        };

        doc.start_view_transition(0);
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.capture_view_transition_old(old).expect("old");
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition(new, 0).expect("activate");

        let mid = LayoutDocument::layout_at(&doc, &sheet, vp, 50, false);
        let btn = doc.find_element_by_id("btn").expect("btn");
        // ::view-transition has ua pointer-events: none so hit_test reaches #btn underneath
        assert_eq!(mid.hit_test(30.0, 30.0), Some(btn));
        // snapshot overlay still paints red on top
        let canvas = mid.paint();
        let p = pixel_at(&canvas, 30, 30);
        assert!(
            p[0] > 240 && p[1] < 10 && p[2] < 10,
            "overlay paints red: {p:?}"
        );
    }

    #[test]
    fn view_transition_js_start_view_transition_promise_ordering() {
        let html = r#"<!doctype html><html><body>
            <div id="stage">before</div>
            <div id="out"></div>
            <script>
                const log = [];
                const vt = document.startViewTransition(() => {
                    log.push("update");
                    document.getElementById("stage").textContent = "after";
                });
                log.push("active:" + (document.activeViewTransition === vt));
                vt.updateCallbackDone.then(() => log.push("updated"));
                vt.ready.then(() => log.push("ready"));
                vt.finished.then(() => {
                    log.push("finished");
                    log.push("cleared:" + (document.activeViewTransition === null));
                    log.push("text:" + document.getElementById("stage").textContent);
                    document.getElementById("out").textContent =
                        log.join(",") === "active:true,update,updated,ready,finished,cleared:true,text:after"
                            ? "PASS" : log.join(",");
                });
            </script>
        </body></html>"#;

        assert_script_pass(html);
    }

    #[test]
    fn view_transition_completion_cleans_overlay_and_restores_live_dom() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            body { background: #ffffff; }
            #hero { position: absolute; left: 10px; top: 10px; width: 40px; height: 40px; background: #ff0000; view-transition-name: hero; }
            ::view-transition-group(hero) { animation-duration: 200ms; animation-timing-function: linear; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='hero'></div></body></html>").expect("doc");
        let vp = Size {
            width: 160.0,
            height: 80.0,
        };

        doc.start_view_transition(0);
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.capture_view_transition_old(old).expect("old");
        let hero = doc.find_element_by_id("hero").expect("hero");
        doc.set_style_property(hero, "left", "100px".to_string());
        doc.set_style_property(hero, "background", "#0000ff".to_string());
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition(new, 0).expect("activate");

        assert!(!doc.advance_view_transition(250, 200));
        let done = LayoutDocument::layout_at(&doc, &sheet, vp, 250, false);
        assert!(find_box_tag(&done, "::view-transition").is_none());
        let canvas = done.paint();
        assert_eq!(&pixel_at(&canvas, 120, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 25, 30)[..3], &[255, 255, 255]);
    }
}

mod top_layer_backdrop_polish {
    use super::*;

    fn click_at(host: &mut EngineHost, x: f32, y: f32) {
        host.input(InputEvent::PointerDown {
            x,
            y,
            button: PointerButton::Primary,
        })
        .expect("down");
        host.input(InputEvent::PointerUp {
            x,
            y,
            button: PointerButton::Primary,
        })
        .expect("up");
        host.input(InputEvent::Click { x, y }).expect("click");
    }

    #[test]
    fn dialog_modal_backdrop_paints_over_max_z_index_and_blocks_background_clicks() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #bg { position: fixed; left: 0; top: 0; width: 400px; height: 300px; z-index: 2147483647; background: #00aa00; border: none; }
            #dlg { margin: 0; left: 150px; top: 100px; width: 100px; height: 80px; border: none; padding: 0; background: #0000ff; }
            #dlg::backdrop { background: #ff0000; }
        </style></head><body>
            <button id="bg">bg</button>
            <dialog id="dlg"></dialog>
            <div id="out">none</div>
            <script>
                document.getElementById("bg").addEventListener("click", () => {
                    document.getElementById("out").textContent = "bg-clicked";
                });
                document.getElementById("dlg").addEventListener("click", () => {
                    document.getElementById("out").textContent = "dlg-clicked";
                });
                document.getElementById("dlg").showModal();
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // top-layer ::backdrop paints over z-index: 2147483647 green #bg
        assert_eq!(&pixel_at(&canvas, 20, 20)[..3], &[255, 0, 0]);
        // dialog itself paints over its backdrop
        assert_eq!(&pixel_at(&canvas, 180, 130)[..3], &[0, 0, 255]);

        // clicking outside dialog hits ::backdrop (which routes to #dlg), never #bg
        click_at(&mut host, 20.0, 20.0);
        assert_eq!(text_of(&mut host, "out"), "dlg-clicked");
    }

    #[test]
    fn dialog_modal_inertness_blocks_clicks_even_with_shrunken_or_hidden_backdrop() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            #bg { position: fixed; left: 0; top: 0; width: 60px; height: 60px; border: none; background: #00aa00; }
            #dlg { margin: 0; left: 150px; top: 100px; width: 100px; height: 80px; border: none; padding: 0; background: #0000ff; }
            #dlg::backdrop { inset: 80px; pointer-events: none; }
            #inner { width: 100px; height: 80px; border: none; background: #0000ff; }
        </style></head><body>
            <button id="bg">bg</button>
            <dialog id="dlg"><button id="inner">in</button></dialog>
            <div id="out">none</div>
            <script>
                document.getElementById("bg").addEventListener("click", () => {
                    document.getElementById("out").textContent = "bg";
                });
                document.getElementById("inner").addEventListener("click", () => {
                    document.getElementById("out").textContent = "inner";
                });
                document.getElementById("dlg").showModal();
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);

        // click background button at (20, 20): must be inert despite shrunken pointer-events:none backdrop
        click_at(&mut host, 20.0, 20.0);
        assert_eq!(text_of(&mut host, "out"), "none");

        // click inside modal dialog still reaches #inner
        click_at(&mut host, 180.0, 130.0);
        assert_eq!(text_of(&mut host, "out"), "inner");
    }

    #[test]
    fn popover_backdrop_ua_fixed_inset_paints_and_pointer_events_none_light_dismiss() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #bg { position: fixed; left: 0; top: 0; width: 80px; height: 80px; border: none; background: #00aa00; }
            #pop { margin: 0; left: 160px; top: 100px; width: 80px; height: 60px; border: none; padding: 0; background: #0000ff; }
            /* author only sets background and tries pointer-events:auto; ua !important keeps light-dismiss working */
            #pop::backdrop { background: rgba(255, 0, 0, 0.5); pointer-events: auto; }
        </style></head><body>
            <button id="bg">bg</button>
            <div id="pop" popover>hi</div>
            <div id="out">init</div>
            <script>
                document.getElementById("pop").showPopover();
                document.getElementById("bg").addEventListener("click", () => {
                    const open = document.getElementById("pop").matches(":popover-open");
                    document.getElementById("out").textContent = "bg-hit:" + open;
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // ua :popover-open::backdrop sets fixed inset:0 so (200, 20) over white body is tinted pink
        let p = pixel_at(&canvas, 200, 20);
        assert!(
            p[0] > 245 && p[1] > 115 && p[1] < 140 && p[2] > 115 && p[2] < 140,
            "popover ::backdrop should tint white body to ~(255,128,128), got {p:?}"
        );

        // clicking #bg at (20, 20) passes through popover::backdrop, light-dismisses #pop, and clicks #bg
        click_at(&mut host, 20.0, 20.0);
        assert_eq!(text_of(&mut host, "out"), "bg-hit:false");
    }

    #[test]
    fn top_layer_backdrop_filter_inverts_page_without_affecting_dialog() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #0000ff; }
            #dlg { margin: 0; left: 150px; top: 100px; width: 100px; height: 80px; border: none; padding: 0; background: #ff0000; }
            #dlg::backdrop { background: transparent; backdrop-filter: invert(1); }
        </style></head><body>
            <dialog id="dlg"></dialog>
            <script>document.getElementById("dlg").showModal();</script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // backdrop outside dialog inverts blue body to yellow
        let bd = pixel_at(&canvas, 30, 30);
        assert!(
            bd[0] > 245 && bd[1] > 245 && bd[2] < 10,
            "backdrop invert: {bd:?}"
        );
        // dialog itself paints on top of its backdrop, untouched red
        let dlg = pixel_at(&canvas, 180, 130);
        assert_eq!(&dlg[..3], &[255, 0, 0]);
    }

    #[test]
    fn stacked_top_layer_modals_and_popovers_preserve_backdrop_interleaving() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            #d1 { margin: 0; left: 20px; top: 20px; width: 200px; height: 150px; border: none; padding: 0; background: #00aa00; }
            #d1::backdrop { background: #222222; }
            #p2 { margin: 0; left: 120px; top: 80px; width: 80px; height: 60px; border: none; padding: 0; background: #0000ff; }
            #p2::backdrop { background: rgba(255, 0, 0, 0.5); }
        </style></head><body>
            <dialog id="d1"></dialog>
            <div id="p2" popover></div>
            <div id="out">none</div>
            <script>
                document.getElementById("d1").showModal();
                document.getElementById("p2").showPopover();
                document.getElementById("p2").addEventListener("click", () => {
                    document.getElementById("out").textContent = "p2-clicked";
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // over #d1 (50, 50), #p2::backdrop (50% red) paints over green #d1
        let over_d1 = pixel_at(&canvas, 50, 50);
        assert!(
            over_d1[0] > 115 && over_d1[1] > 70 && over_d1[1] < 105,
            "second top-layer backdrop should paint over first dialog: {over_d1:?}"
        );
        // #p2 itself paints solid blue over its own backdrop
        assert_eq!(&pixel_at(&canvas, 150, 100)[..3], &[0, 0, 255]);

        // clicking #p2 opened on top of modal #d1 is not blocked by #d1's inertness
        click_at(&mut host, 150.0, 100.0);
        assert_eq!(text_of(&mut host, "out"), "p2-clicked");
    }

    #[test]
    fn non_modal_dialog_has_no_backdrop_and_closing_modal_restores_clicks() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #bg { position: fixed; left: 0; top: 0; width: 60px; height: 60px; border: none; background: #00aa00; }
            #dlg { margin: 0; left: 150px; top: 100px; width: 80px; height: 60px; border: none; padding: 0; background: #0000ff; }
            #dlg::backdrop { background: #ff0000; }
        </style></head><body>
            <button id="bg">bg</button>
            <dialog id="dlg" open><button id="close-dlg">x</button></dialog>
            <button id="snap">s</button>
            <div id="out">0</div>
            <script>
                let n = 0;
                document.getElementById("bg").addEventListener("click", () => {
                    n += 1;
                    document.getElementById("out").textContent = String(n);
                });
                document.getElementById("snap").addEventListener("click", () => {
                    const d = document.getElementById("dlg");
                    if (d.open) d.close();
                    else d.showModal();
                });
                document.getElementById("close-dlg").addEventListener("click", () => {
                    document.getElementById("dlg").close();
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let c0 = render_frame(&mut host);
        // non-modal <dialog open> renders no ::backdrop, leaving white body at (200, 20)
        assert_eq!(&pixel_at(&c0, 200, 20)[..3], &[255, 255, 255]);
        // background button is clickable
        click_at(&mut host, 20.0, 20.0);
        assert_eq!(text_of(&mut host, "out"), "1");

        // close non-modal then open modal -> red backdrop paints
        snap(&mut host);
        snap(&mut host);
        let c1 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c1, 200, 20)[..3], &[255, 0, 0]);
        // close modal via button inside dialog -> backdrop gone and clicks restored
        assert!(host.click_id("close-dlg").expect("close modal"));
        let c2 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c2, 200, 20)[..3], &[255, 255, 255]);
        click_at(&mut host, 20.0, 20.0);
        assert_eq!(text_of(&mut host, "out"), "2");
    }

    #[test]
    fn backdrop_inherits_custom_properties_and_supports_color_5() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #dlg {
                --tint: hsl(from red calc(h + 120) s l);
                margin: 0; left: 150px; top: 100px; width: 80px; height: 60px; border: none; padding: 0; background: #0000ff;
            }
            #dlg::backdrop { background: var(--tint); }
        </style></head><body>
            <dialog id="dlg"></dialog>
            <script>document.getElementById("dlg").showModal();</script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // ::backdrop inherits --tint from originating <dialog> and resolves relative hsl to green
        assert_eq!(&pixel_at(&canvas, 30, 30)[..3], &[0, 255, 0]);
    }

    #[test]
    fn svg_data_url_renders_with_outlined_parse_svg_and_color_5() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            img { display: block; width: 40px; height: 40px; }
        </style></head><body>
            <img src="data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='40'%20height='40'%3E%3Crect%20width='40'%20height='40'%20fill='hsl(from%20red%20calc(h%20%2B%20240)%20s%20l)'/%3E%3C/svg%3E" />
        </body></html>"#;

        let mut host = open_host(
            html,
            Size {
                width: 60.0,
                height: 60.0,
            },
        );
        let canvas = render_frame(&mut host);
        let p = pixel_at(&canvas, 20, 20);
        assert!(
            p[2] > 240 && p[0] < 10 && p[1] < 10,
            "data url svg with Color 5 fill: {p:?}"
        );
    }
}

mod container_queries_l3_style_and_cq_units {
    use super::*;

    #[test]
    fn style_query_basic_custom_property_and_dynamic_toggle() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #host { --theme: dark; width: 200px; }
            #box { width: 40px; height: 40px; background: #ff0000; }
            @container style(--theme: dark) {
                #box { width: 120px; background: #0000ff; }
            }
            @container style(--theme: light) {
                #box { width: 80px; background: #00aa00; }
            }
        </style></head><body>
            <div id="host"><div id="box"></div></div>
            <button id="snap">s</button>
            <div id="out"></div>
            <script>
                const host = document.getElementById("host");
                const box = document.getElementById("box");
                const out = document.getElementById("out");
                const measure = () => {
                    out.textContent = String(Math.round(box.getBoundingClientRect().width));
                };
                let step = 0;
                document.getElementById("snap").addEventListener("click", () => {
                    step += 1;
                    if (step === 1) host.style.setProperty("--theme", "light");
                    else if (step === 2) host.style.removeProperty("--theme");
                    measure();
                });
                measure();
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let c0 = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "120");
        assert_eq!(&pixel_at(&c0, 20, 20)[..3], &[0, 0, 255]);

        snap(&mut host);
        let c1 = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "80");
        assert_eq!(&pixel_at(&c1, 20, 20)[..3], &[0, 170, 0]);

        snap(&mut host);
        let c2 = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "120");
        assert_eq!(&pixel_at(&c2, 20, 20)[..3], &[0, 0, 255]);
    }

    #[test]
    fn style_query_boolean_presence_initial_and_inheritance() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #a { --flag: 1; }
            #b { --flag: initial; }
            .t { width: 30px; height: 20px; }
            @container style(--flag) {
                .t { width: 90px; }
            }
            @container style(--flag: initial) {
                .t { height: 50px; }
            }
        </style></head><body>
            <div id="a"><div id="mid"><div id="ta" class="t"></div></div></div>
            <div id="b"><div id="tb" class="t"></div></div>
            <div id="c"><div id="tc" class="t"></div></div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.width)}x${Math.round(b.height)}`;
                };
                document.getElementById("out").textContent = [r("ta"), r("tb"), r("tc")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // #ta inherits --flag: 1 from #a through #mid, while #tb and #tc match initial
        assert_eq!(text_of(&mut host, "out"), "90x20,30x50,30x50");
    }

    #[test]
    fn style_query_boolean_combinators_and_kleene_not_semantics() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #p { --a: 1; --b: 2; }
            .box { width: 20px; height: 20px; }
            @container style((--a: 1) and (--b: 2)) { #and_ok { width: 60px; } }
            @container style((--a: 1) and (--b: 9)) { #and_no { width: 60px; } }
            @container style((--a: 9) or (--b: 2)) { #or_ok { width: 70px; } }
            @container not style(--a: 9) { #not_outer { width: 80px; } }
            @container style(not (--a: 9)) { #not_inner { width: 90px; } }
            @container nonexistent not style(--a: 1) { #kleene { width: 100px; } }
        </style></head><body>
            <div id="p">
                <div id="and_ok" class="box"></div>
                <div id="and_no" class="box"></div>
                <div id="or_ok" class="box"></div>
                <div id="not_outer" class="box"></div>
                <div id="not_inner" class="box"></div>
                <div id="kleene" class="box"></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("and_ok"), w("and_no"), w("or_ok"), w("not_outer"), w("not_inner"), w("kleene")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // missing named container yields unknown under kleene logic so not remains false
        assert_eq!(text_of(&mut host, "out"), "60,20,70,80,90,20");
    }

    #[test]
    fn style_query_named_normal_container_and_multi_name_list() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #outer { container-name: card sidebar; --variant: hero; }
            #inner { --variant: plain; }
            #t { width: 20px; height: 20px; }
            @container card style(--variant: hero) { #t { width: 110px; } }
            @container sidebar style(--variant: hero) { #t { height: 45px; } }
            @container card style(--variant: plain) { #t { width: 5px; } }
        </style></head><body>
            <div id="outer"><div id="inner"><div id="t"></div></div></div>
            <div id="out"></div>
            <script>
                const b = document.getElementById("t").getBoundingClientRect();
                document.getElementById("out").textContent = `${Math.round(b.width)}x${Math.round(b.height)}`;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // skips closer unnamed #inner and matches both names on container-type: normal #outer
        assert_eq!(text_of(&mut host, "out"), "110x45");
    }

    #[test]
    fn style_query_combined_with_size_query_and_cascading_custom_prop() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #wide { container-type: inline-size; width: 260px; --elevated: yes; }
            #narrow { container-type: inline-size; width: 140px; --elevated: yes; }
            .card { --pad: 10px; width: 50px; height: 20px; }
            .leaf { width: var(--pad); height: 20px; background: #00aa00; }
            @container (min-width: 200px) and style(--elevated: yes) {
                .card { --pad: 75px; width: 100px; }
            }
        </style></head><body>
            <div id="wide"><div id="c1" class="card"><div id="l1" class="leaf"></div></div></div>
            <div id="narrow"><div id="c2" class="card"><div id="l2" class="leaf"></div></div></div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [w("c1"), w("l1"), w("c2"), w("l2")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "100,75,50,10");
    }

    #[test]
    fn style_query_registered_property_and_var_in_query_value() {
        let html = r#"<!doctype html><html><head><style>
            @property --scale { syntax: "<number>"; inherits: true; initial-value: 1; }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #wrap { --scale: calc(1 + 1); --target: 2; --token: accent; --want: accent; }
            #box { width: 20px; height: 20px; }
            @container style(--scale: 2) { #box { width: 85px; } }
            @container style(--token: var(--want)) { #box { height: 55px; } }
        </style></head><body>
            <div id="wrap"><div id="box"></div></div>
            <div id="out"></div>
            <script>
                const b = document.getElementById("box").getBoundingClientRect();
                document.getElementById("out").textContent = `${Math.round(b.width)}x${Math.round(b.height)}`;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "85x55");
    }

    #[test]
    fn inline_size_containment_limits_flex_contributions_without_clipping_contents() {
        assert_script_pass(
            r#"<!doctype html><style>
                section { display:flex; width:1152px }
                header { width:66.6667%; flex:1 0 auto; max-width:592px }
                main { flex-grow:1 }
                article { display:flex; width:100% }
                aside { width:100%; max-width:640px }
                pre { display:flex; width:100%; margin:0; container-type:inline-size }
                span { width:800px; height:10px; flex:none }
            </style>
            <section><header></header><main><article><aside><pre><span></span></pre></aside></article></main></section>
            <p id="out"></p><script>
                const panel = document.querySelector("pre");
                const width = () => document.querySelector("main").offsetWidth;
                const sizes = [width(), panel.firstChild.offsetWidth];
                panel.style.containIntrinsicWidth = "588px";
                sizes.push(width());
                panel.style.containerType = "normal";
                sizes.push(width());
                document.getElementById("out").textContent =
                    sizes.join() === "560,800,588,640" ? "PASS" : sizes.join();
            </script>"#,
        );
    }

    #[test]
    fn size_containment_respects_axes_intrinsic_sizes_and_explicit_dimensions() {
        assert_script_pass(
            r#"<!doctype html><style>
                * { box-sizing:border-box }
                main { width:400px }
                main > div { display:inline-block; padding:8px; vertical-align:top }
                i { display:block; width:217px; height:53px }
            </style><main></main><p id="out"></p><script>
                const sizes = [];
                for (const style of [
                    "contain:inline-size",
                    "container-type:size; contain-intrinsic-size:42px 32px",
                    "writing-mode:vertical-rl; container-type:inline-size; contain-intrinsic-inline-size:80px",
                    "writing-mode:vertical-rl; contain:size; contain-intrinsic-size:55px 38px",
                    "display:inline-flex; contain:strict; min-height:44px",
                    "display:inline-grid; grid-template-columns:75px; contain:size; contain-intrinsic-size:24px 23px",
                    "display:inline-grid; contain:size; width:120px",
                    "display:block; contain:size; aspect-ratio:2",
                    "display:table; contain:size",
                    "contain:content"
                ]) {
                    const box = document.createElement("div");
                    box.style.cssText = style;
                    box.appendChild(document.createElement("i"));
                    document.querySelector("main").appendChild(box);
                    sizes.push(box.offsetWidth + "x" + box.offsetHeight);
                }
                document.getElementById("out").textContent =
                    sizes.join() === "16x69,58x48,233x96,71x54,16x44,40x39,120x16,400x200,233x69,233x69"
                    ? "PASS" : sizes.join();
            </script>"#,
        );
    }

    #[test]
    fn preferred_ratios_defer_to_content_unless_the_minimum_is_overridden() {
        assert_script_pass(
            r#"<!doctype html><style>
                section { width:100px; aspect-ratio:2; contain:inline-size }
                section > div { height:80px }
            </style><p id="out"></p><script>
                const heights = [];
                for (const style of [
                    "", "display:flex", "display:grid", "overflow:clip", "overflow:hidden",
                    "min-height:0", "max-height:70px", "contain:size", "contain:none"
                ]) {
                    const box = document.createElement("section");
                    box.style.cssText = style;
                    box.appendChild(document.createElement("div"));
                    document.body.appendChild(box);
                    heights.push(box.offsetHeight);
                }
                document.getElementById("out").textContent =
                    heights.join() === "80,80,80,80,50,50,70,50,80" ? "PASS" : heights.join();
            </script>"#,
        );
    }

    #[test]
    fn percentages_in_flex_items_distinguish_preferred_and_intrinsic_heights() {
        assert_script_pass(
            r#"<!doctype html><style>
                section { display:flex; width:100px; aspect-ratio:2 }
                section > div { height:50% }
            </style><p id="out"></p><script>
                const heights = [];
                for (const style of [
                    "", "flex-direction:column", "aspect-ratio:auto; contain:size; contain-intrinsic-height:50px"
                ]) {
                    const box = document.createElement("section");
                    box.style.cssText = style;
                    box.appendChild(document.createElement("div"));
                    document.body.appendChild(box);
                    heights.push(box.offsetHeight, box.firstChild.offsetHeight);
                }
                document.getElementById("out").textContent =
                    heights.join() === "50,25,50,25,50,0" ? "PASS" : heights.join();
            </script>"#,
        );
    }

    #[test]
    fn contained_images_lose_natural_ratios_and_keep_css_ratios() {
        assert_script_pass(
            r#"<!doctype html><style>canvas { contain:size; width:120px }</style>
            <canvas></canvas><canvas style="contain:inline-size"></canvas>
            <canvas style="aspect-ratio:auto 3"></canvas><canvas style="contain-intrinsic-height:40px"></canvas>
            <p id="out"></p><script>
                const heights = [...document.querySelectorAll("canvas")].map(e => e.offsetHeight).join();
                document.getElementById("out").textContent = heights === "0,150,40,40" ? "PASS" : heights;
            </script>"#,
        );
    }

    #[test]
    fn cq_units_size_vs_inline_size_nested_fallback_and_viewport_fallback() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #outer { container-type: size; width: 300px; height: 200px; }
            #inner { container-type: inline-size; width: 120px; height: 80px; }
            #a { width: 10cqw; height: 10cqh; }
            #b { width: 10cqi; height: 10cqb; }
            #c { width: 10cqmin; height: 10cqmax; }
            #nested { width: 10cqw; height: 10cqh; }
            #nested_mm { width: 10cqmin; height: 10cqmax; }
            #vp { width: 10cqw; height: 10cqh; }
        </style></head><body>
            <div id="outer">
                <div id="a"></div>
                <div id="b"></div>
                <div id="c"></div>
                <div id="inner">
                    <div id="nested"></div>
                    <div id="nested_mm"></div>
                </div>
            </div>
            <div id="vp"></div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.width)}x${Math.round(b.height)}`;
                };
                document.getElementById("out").textContent = [
                    r("a"), r("b"), r("c"), r("nested"), r("nested_mm"), r("vp")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // outer 300x200, nested inline-size 120 inherits cqh=200 from outer, vp falls back to 400x300
        assert_eq!(
            text_of(&mut host, "out"),
            "30x20,30x20,20x30,12x20,12x20,40x30"
        );
    }

    #[test]
    fn cq_units_vertical_writing_mode_swaps_cqi_and_cqb() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #vert {
                writing-mode: vertical-rl;
                container-type: size;
                width: 160px;
                height: 240px;
            }
            #phys { width: 10cqw; height: 10cqh; }
            #logi { width: 10cqi; height: 10cqb; }
        </style></head><body>
            <div id="vert">
                <div id="phys"></div>
                <div id="logi"></div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.width)}x${Math.round(b.height)}`;
                };
                document.getElementById("out").textContent = [r("phys"), r("logi")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // physical cqw/cqh stay 16/24 while logical cqi/cqb swap to 24/16 in vertical-rl
        assert_eq!(text_of(&mut host, "out"), "16x24,24x16");
    }

    #[test]
    fn cq_units_in_math_functions_font_size_padding_and_grid_tracks() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #c { container-type: size; width: 200px; height: 100px; }
            #box {
                width: calc(20cqw + 10px);
                height: round(up, 15cqh, 10px);
                padding-left: min(10cqw, 15px);
                font-size: 10cqw;
            }
            #grid { display: grid; grid-template-columns: 25cqw 50cqw; }
            .cell { height: 20px; }
        </style></head><body>
            <div id="c">
                <div id="box"></div>
                <div id="grid"><div id="g1" class="cell"></div><div id="g2" class="cell"></div></div>
            </div>
            <div id="out"></div>
            <script>
                const box = document.getElementById("box");
                const b = box.getBoundingClientRect();
                const g1 = document.getElementById("g1").getBoundingClientRect();
                const g2 = document.getElementById("g2").getBoundingClientRect();
                document.getElementById("out").textContent = [
                    Math.round(b.width), Math.round(b.height),
                    Math.round(g1.width), Math.round(g2.width), Math.round(g2.left)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // 20cqw+10px=50, round(up,15cqh,10px)=20, grid tracks 50 and 100
        assert_eq!(text_of(&mut host, "out"), "50,20,50,100,50");
    }

    #[test]
    fn computed_styles_read_cq_units_against_the_container_without_container_rules() {
        let html = r#"<!doctype html><html><head><style>
            body { margin: 0; font: 16px sans-serif; }
            .c { container-type: inline-size; width: 200px; font-size: 5cqw; }
            h1 { margin: 0; font-size: min(10cqw, 6rem); letter-spacing: -.02em; }
            #p { padding-left: 5cqw; width: 50cqw; margin-top: 2cqi; }
        </style></head><body>
            <div class="c"><h1 id="h">Heading</h1><div id="p">x</div><span id="s">s</span></div>
            <h1 id="o">Outside</h1>
            <div id="out"></div>
            <script>
                const read = (id, props) => {
                    const style = getComputedStyle(document.getElementById(id));
                    return props.map((prop) => style[prop]).join(" ");
                };
                document.getElementById("out").textContent = [
                    read("h", ["fontSize", "letterSpacing"]),
                    read("p", ["paddingLeft", "width", "marginTop"]),
                    read("o", ["fontSize", "letterSpacing"]),
                    read("s", ["fontSize"]),
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // the 400px viewport sizes the heading outside and the container's own font, a 200px
        // container the ones inside
        assert_eq!(
            text_of(&mut host, "out"),
            "20px -0.4px,10px 100px 4px,40px -0.8px,20px"
        );
    }

    #[test]
    fn a_fieldset_lists_the_controls_inside_it() {
        let html = r#"<!doctype html><html><body>
            <form><fieldset id="f"><legend>l</legend><input name="a"><div><select id="s"></select></div>
            <fieldset id="inner"><button name="b"></button></fieldset><output></output><p>text</p></fieldset></form>
            <div id="out"></div>
            <script>
                const set = document.getElementById("f");
                const before = set.elements.length;
                set.append(document.createElement("textarea"));
                document.getElementById("out").textContent = [
                    before,
                    [...set.elements].map((e) => e.localName).join(" "),
                    set.elements.a.localName,
                    document.getElementById("inner").elements.length,
                    set.elements instanceof HTMLCollection,
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "5,input select fieldset button output textarea,input,1,true"
        );
    }

    #[test]
    fn a_table_cell_height_is_the_least_it_takes() {
        let html = r##"<!doctype html><html><body style="margin: 0">
            <style>td { padding: 4px } i { display: block; width: 10px; height: 40px }</style>
            <table><tr><td id="a" style="height: 10px"><i></i></td></tr></table>
            <table style="border-collapse: collapse"><tr><td id="b" style="height: 10px; border: 1px solid"><i></i></td></tr></table>
            <table><tr><td id="c" style="height: 10px; box-sizing: border-box; padding: 10px"><i></i></td></tr></table>
            <table><tr><td id="d" style="height: 60px"><i></i></td></tr></table>
            <div id="out"></div>
            <script>
                document.getElementById("out").textContent = [..."abcd"].map((id) => document.getElementById(id).getBoundingClientRect().height).join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "48 49 60 68");
    }

    #[test]
    fn collapsed_table_cells_meet_in_the_middle_of_their_borders() {
        let html = r##"<!doctype html><html><body style="margin: 8px">
            <style>table { border-collapse: collapse } td { padding: 4px } i { display: block; width: 10px; height: 18px }</style>
            <table id="a" style="border: 4px solid"><tbody id="b"><tr id="r"><td id="a1" style="border: 1px solid"><i></i></td><td id="a2" style="border: 6px solid"><i></i></td></tr><tr><td id="a3" style="border: 2px dashed"><i></i></td><td id="a4"><i></i></td></tr></tbody></table>
            <div id="out"></div>
            <script>
                document.getElementById("out").textContent = ["b", "r", "a1", "a2", "a3", "a4"].map((id) => {
                    const el = document.getElementById(id);
                    const box = el.getBoundingClientRect();
                    return [box.x, box.y, box.width, box.height, el.clientTop, el.clientLeft].join(" ");
                }).join(",");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "10 11 47 63 0 0,10 11 47 32 0 0,10 11 23 32 2 2,33 11 24 32 3 3,10 43 23 31 1 2,33 43 24 31 3 1"
        );
    }

    #[test]
    fn a_slotted_positioned_box_paints_over_an_absolute_one_before_its_slot() {
        let html = r##"<!doctype html><html><body style="margin: 0">
            <div id="host" style="position: relative; height: 60px"></div>
            <div id="out"></div>
            <script>
                const host = document.getElementById("host");
                host.attachShadow({ mode: "open" }).innerHTML =
                    '<div id="under" style="position: absolute; left: 0; top: 0; width: 40px; height: 40px"></div><slot></slot>';
                host.innerHTML = '<div id="over" style="position: relative; width: 40px; height: 40px"></div>';
                document.getElementById("out").textContent = document.elementFromPoint(20, 20).id;
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "over");
    }

    #[test]
    fn a_positioned_shadow_box_after_its_slot_paints_over_an_absolute_slotted_one() {
        let html = r##"<!doctype html><html><body style="margin: 0">
            <div id="host" style="position: relative; height: 60px"><div id="under" style="position: absolute; left: 0; top: 0; width: 40px; height: 40px"></div></div>
            <div id="out"></div>
            <script>
                document.getElementById("host").attachShadow({ mode: "open" }).innerHTML =
                    '<slot></slot><div id="over" style="position: relative; width: 40px; height: 40px"></div>';
                const ids = document.elementsFromPoint(20, 20).map((node) => node.id || node.localName);
                document.getElementById("out").textContent = [document.elementFromPoint(20, 20).id, ...ids].join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "host host under host body html");
    }

    #[test]
    fn number_email_and_url_inputs_check_their_range_step_and_form() {
        let html = r##"<!doctype html><html><body>
            <input id="n" type="number" min="1" max="10" step="2"><input id="e" type="email"><input id="u" type="url">
            <div id="out"></div>
            <script>
                const seen = [];
                const flags = (input) => ["rangeUnderflow", "rangeOverflow", "stepMismatch", "typeMismatch"]
                    .map((flag) => input.validity[flag] ? 1 : 0).join("") + ":" + input.value;
                const n = document.getElementById("n"), e = document.getElementById("e"), u = document.getElementById("u");
                for (const value of ["3", "4", "0", "11", ".5"]) {
                    n.value = value;
                    seen.push(flags(n));
                }
                n.value = "9";
                n.stepUp(5);
                seen.push(n.value);
                n.value = "3";
                n.stepDown(4);
                seen.push(n.value);
                e.value = " a@b ";
                seen.push(flags(e));
                for (const value of ["mailto:a", "x"]) {
                    u.value = value;
                    seen.push(flags(u));
                }
                document.getElementById("out").textContent = seen.join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "0000:3 0010:4 1010:0 0100:11 1010:.5 9 1 0000:a@b 0000:mailto:a 0001:x"
        );
    }

    #[test]
    fn date_and_time_inputs_read_write_and_step_their_values() {
        let html = r##"<!doctype html><html><body>
            <input id="d" type="date" min="2026-01-01"><input id="m" type="month"><input id="w" type="week">
            <input id="t" type="time"><input id="l" type="datetime-local"><input id="x">
            <div id="out"></div>
            <script>
                const seen = [];
                const field = (id) => document.getElementById(id);
                const d = field("d"), m = field("m"), w = field("w"), t = field("t"), l = field("l");
                d.value = "2026-02-29";
                seen.push(JSON.stringify(d.value));
                d.value = "2025-12-31";
                seen.push(d.valueAsNumber, d.validity.rangeUnderflow, d.validationMessage !== "");
                d.valueAsDate = new Date(Date.UTC(2026, 6, 4, 23, 59));
                d.stepUp(3);
                seen.push(d.value);
                m.value = "2026-12";
                m.stepUp();
                seen.push(m.value, m.valueAsNumber, m.valueAsDate.toISOString());
                w.valueAsDate = new Date(Date.UTC(2026, 0, 1));
                seen.push(w.value);
                w.value = "2026-W53";
                w.stepUp();
                seen.push(w.value);
                t.value = "23:59";
                t.stepUp();
                seen.push(t.value);
                t.valueAsNumber = 3723250;
                seen.push(t.value);
                l.value = "2026-05-05 10:00:00";
                seen.push(l.value, String(l.valueAsDate));
                try {
                    field("x").valueAsDate = new Date(0);
                } catch (error) {
                    seen.push(error.name);
                }
                field("out").textContent = seen.join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "\"\" 1767139200000 true true 2026-07-07 2027-01 684 2027-01-01T00:00:00.000Z \
             2026-W01 2027-W01 23:59 01:02:03.250 2026-05-05T10:00 null InvalidStateError"
        );
    }

    #[test]
    fn a_nested_column_inside_an_open_flexed_height_leaves_its_percentages_open() {
        let html = r##"<!doctype html><html><body style="margin:0">
            <div id="host"></div>
            <div id="out"></div>
            <script>
                const host = document.getElementById("host");
                const seen = [];
                for (const inner of [
                    '<div style="flex:1"><div id=k style="height:100%"></div></div>',
                    '<div style="flex-grow:1"><div id=k style="height:100%"></div></div>',
                    '<div style="flex:1 1 0px"><div id=k style="height:100%"></div></div>',
                    '<b style="display:block"><i id=k style="display:block;height:100%"></i></b>',
                ]) {
                    host.innerHTML = `<div style="display:flex;flex-direction:column;width:100px;min-height:100px"><div class=i style="flex:1;display:flex;flex-direction:column">${inner}</div></div>`;
                    const k = document.getElementById("k");
                    seen.push(k.parentElement.getBoundingClientRect().height + "/" + k.getBoundingClientRect().height);
                }
                document.getElementById("out").textContent = seen.join(" ");
            </script>
        </body></html>"##;
        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "100/0 100/0 100/100 0/0");
    }

    #[test]
    fn a_flexed_column_item_gives_percentages_a_base_only_when_its_basis_is_definite() {
        let html = r##"<!doctype html><html><body style="margin:0">
            <div id="host"></div>
            <div id="out"></div>
            <script>
                const host = document.getElementById("host");
                const seen = [];
                for (const [container, item] of [
                    ["min-height:100px", "flex:1"],
                    ["min-height:100px", "flex-grow:1"],
                    ["min-height:100px", "flex:1 1 0px"],
                    ["min-height:100px", "height:60px;flex-grow:1"],
                    ["height:100px", "flex:1"],
                ]) {
                    host.innerHTML = `<div style="display:flex;flex-direction:column;width:100px;${container}">` +
                        `<div style="${item}"><div style="height:100%"></div></div></div>`;
                    const flexed = host.firstChild.firstChild;
                    seen.push(flexed.getBoundingClientRect().height + "/" + flexed.firstChild.getBoundingClientRect().height);
                }
                document.getElementById("out").textContent = seen.join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "100/0 100/0 100/100 100/100 100/100"
        );
    }

    #[test]
    fn a_column_item_takes_its_flex_basis_over_its_content_height() {
        let html = r##"<!doctype html><html><body style="margin:0">
            <div id="c" style="display:flex;flex-direction:column;min-height:100px;width:100px">
                <div style="flex:0 0 50px"></div><div style="flex-basis:20px">x</div><div style="flex-shrink:0;flex-basis:30px"></div>
            </div>
            <div id="out"></div>
            <script>
                document.getElementById("out").textContent = [...document.getElementById("c").children]
                    .map((item) => item.getBoundingClientRect().height).join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "50 20 30");
    }

    #[test]
    fn text_align_last_places_the_last_line_and_the_line_before_a_break() {
        let html = r##"<!doctype html><html><body style="margin:0">
            <p id="a" style="width:200px;margin:0;text-align-last:center"><span>abc</span><br><span>de</span></p>
            <p id="b" style="width:200px;margin:0;text-align:center;text-align-last:right"><span>abc</span></p>
            <div style="text-align-last:end"><p id="c" style="width:200px;margin:0"><span>abc</span></p></div>
            <div id="out"></div>
            <script>
                // the middle of each centred span, and the right edge of each right-aligned one
                const box = (selector) => document.querySelector(selector).getBoundingClientRect();
                const middle = (selector) => Math.round((box(selector).left + box(selector).right) / 2);
                document.getElementById("out").textContent = [
                    middle("#a span"), middle("#a span:last-child"),
                    Math.round(box("#b span").right), Math.round(box("#c span").right),
                ].join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "100 100 200 200");
    }

    #[test]
    fn a_first_letter_rule_styles_the_first_letter_and_its_punctuation() {
        let html = r##"<!doctype html><html><head><meta charset="utf-8"><style>
            body { margin: 0; font: 16px sans-serif }
            p { margin: 0; width: 300px }
            .big::first-letter { font-size: 48px }
            .drop::first-letter { float: left; font-size: 48px; line-height: 1 }
        </style></head><body>
            <p id="big" class="big">“Hello</p>
            <p id="drop" class="drop">Hello world</p>
            <p id="flex" class="big" style="display: flex">Hello</p>
            <p id="plain">Hello</p>
            <div id="out"></div>
            <script>
                const rect = (id, index) => {
                    const range = new Range(), text = document.getElementById(id).firstChild;
                    range.setStart(text, index);
                    range.setEnd(text, index + 1);
                    return range.getBoundingClientRect();
                };
                const height = (id, index) => Math.round(rect(id, index).height);
                const selection = getSelection();
                selection.selectAllChildren(document.getElementById("drop"));
                document.getElementById("out").textContent = [
                    height("big", 0) === height("big", 1),
                    height("big", 1) > 2 * height("big", 2),
                    height("drop", 1) < height("drop", 0),
                    rect("drop", 1).left >= rect("drop", 0).right - 1 && rect("drop", 0).right > 10,
                    height("flex", 0) === height("plain", 0),
                    JSON.stringify(selection.toString()),
                    getComputedStyle(document.getElementById("big"), "::first-letter").fontSize,
                ].join("|");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "true|true|true|true|true|\"Hello world\"|48px"
        );
    }

    #[test]
    fn checkboxes_radios_and_ranges_keep_their_platform_size_until_a_grid_or_flexbox_stretches_them()
     {
        let html = r##"<!doctype html><html><body style="margin:0">
            <input id="box" type="checkbox"><input id="dot" type="radio"><input id="range" type="range">
            <input id="bare" type="checkbox" style="appearance:none">
            <input id="padded" type="checkbox" style="padding:5px">
            <div style="display:grid;width:300px;height:60px"><input id="grid" type="checkbox"></div>
            <div style="display:flex;width:300px;height:60px"><input id="flex" type="range"></div>
            <div style="display:flex;width:300px;height:60px"><input id="color" type="color"></div>
            <div id="out"></div>
            <script>
                const size = (id) => {
                    const box = document.getElementById(id).getBoundingClientRect();
                    return Math.round(box.width) + "x" + Math.round(box.height);
                };
                document.getElementById("out").textContent =
                    ["box", "dot", "range", "bare", "padded", "grid", "flex"].map(size).join(" ") +
                    " " + (size("color") !== "300x60");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "13x13 13x13 129x16 0x0 13x13 293x54 129x56 true"
        );
    }

    #[test]
    fn a_percentage_inset_resolves_against_an_auto_height_containing_block_laid_out_twice() {
        let html = r##"<!doctype html><html><body style="margin:0">
            <div style="display:flex;height:100px">
                <div>
                    <div style="height:100%;position:relative">
                        <div id="node" style="position:absolute;width:100px">
                            <div style="display:grid;padding:10px">
                                <div id="handle" style="position:absolute;top:50%;width:6px;height:6px"></div>
                                <div style="height:40px"></div>
                            </div>
                        </div>
                    </div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const y = (id) => document.getElementById(id).getBoundingClientRect().top;
                document.getElementById("out").textContent = String(y("handle") - y("node"));
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "30");
    }

    #[test]
    fn svg_text_measures_its_advance_by_its_font_ascent_and_descent() {
        let html = r##"<!doctype html><html><body style="margin:0">
            <svg width="300" height="100" style="display:block;font:20px sans-serif">
                <text id="plain" x="10" y="40">Label</text>
                <text id="spans" x="150" y="40"><tspan>La</tspan><tspan>bel</tspan></text>
            </svg>
            <span id="html" style="font:20px sans-serif">Label</span>
            <div id="out"></div>
            <script>
                const box = (id) => document.getElementById(id).getBoundingClientRect();
                const html = box("html");
                const near = (a, b) => Math.abs(a - b) < 0.6;
                document.getElementById("out").textContent = ["plain", "spans"].map((id) => {
                    const text = box(id);
                    return [near(text.left, id === "plain" ? 10 : 150), near(text.width, html.width),
                        near(text.height, html.height)].join(" ");
                }).join("|");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "true true true|true true true");
    }

    #[test]
    fn an_element_whose_first_word_wraps_starts_on_the_next_line() {
        let html = r##"<!doctype html><html><body style="margin:0;font:20px sans-serif">
            <div style="width:90px">aaaa <span id="a" style="padding-left:6px">bbbbbbb</span></div>
            <div style="width:90px">aaaa <a id="b" href="#"><img style="width:80px;height:5px"></a></div>
            <div id="out"></div>
            <script>
                const rects = (id) => document.getElementById(id).getClientRects();
                document.getElementById("out").textContent = ["a", "b"]
                    .map((id) => {
                        const first = rects(id)[0];
                        const line = document.getElementById(id).parentNode.getBoundingClientRect();
                        return rects(id).length + " " + first.left + " " + (first.top > line.top + 10);
                    })
                    .join("|");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "1 0 true|1 0 true");
    }

    #[test]
    fn form_controls_stay_one_box_whatever_display_they_are_given() {
        let html = r##"<!doctype html><html><body style="margin:0;font:16px sans-serif">
            <div><input id="a" style="display:inline"><input id="b" type="submit" value="Go" style="display:inline"><input id="c" style="display:inline;appearance:none"><textarea id="d" style="display:inline;appearance:none"></textarea></div>
            <input id="e" style="display:table"><input id="f" style="display:table-cell"><select id="g" style="display:list-item"><option>a</option></select>
            <input id="h" type="hidden" style="display:inline"><input id="i" style="display:contents"><button id="j" style="display:contents">j</button><meter id="k" style="display:inline"></meter>
            <div id="out"></div>
            <script>
                const ids = "abcdefghijk".split("");
                document.getElementById("out").textContent = ids
                    .map((id) => {
                        const element = document.getElementById(id);
                        return getComputedStyle(element).display + ":" + (element.getBoundingClientRect().width > 10);
                    })
                    .join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "inline-block:true inline-block:true inline:true inline:true block:true inline-block:true block:true none:false none:false contents:false inline-block:true"
        );
    }

    #[test]
    fn a_collapsed_space_between_elements_stays_outside_both_in_its_own_font() {
        let html = r##"<!doctype html><html><body style="margin:0;font:20px sans-serif">
            <div><span id="a">ab</span> <span id="b">ab</span></div>
            <div><img style="width:20px;height:5px"> <span id="c">ab</span></div>
            <div><span id="d">ab </span><span id="e">ab</span></div>
            <div><span id="f" style="font-size:5px">ab</span> <span id="g">cd</span></div>
            <div><span id="h">ab</span> <img style="width:20px;height:5px"></div>
            <div><span id="i">ab</span> <span id="j" style="white-space:pre">ab</span></div>
            <div id="out"></div>
            <script>
                const box = (id) => document.getElementById(id).getBoundingClientRect();
                const width = (id) => box(id).width;
                const near = (a, b) => Math.abs(a - b) < 0.05;
                const space = box("b").left - box("a").right;
                document.getElementById("out").textContent = [
                    space > 2,
                    near(width("a"), width("b")),
                    near(box("c").left, 20 + space),
                    width("d") > width("e") + 2,
                    near(box("g").left - box("f").right, space),
                    near(width("h"), width("a")),
                    near(width("i"), width("j")),
                ].join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "true true true true true true true"
        );
    }

    #[test]
    fn a_shrink_to_fit_box_takes_no_width_for_spaces_at_either_end_of_its_line() {
        let html = r##"<!doctype html><html><body style="margin:0;font:20px sans-serif">
            <span id="word">Docs</span> <span id="pair">a b</span>
            <div style="display:flex"><a id="a" style="display:block"> <span>Docs</span> </a></div>
            <div><a id="b" style="display:inline-block"> <span> <span>Docs</span> </span> </a></div>
            <div style="display:flex"><a id="c" style="display:block"><b>a</b> <span>b</span> </a></div>
            <div style="display:flex"><a id="d" style="display:block">a<span> b</span></a></div>
            <div style="display:flex"><a id="e" style="display:block"><span>a</span><span> </span><span>b</span></a></div>
            <div style="display:flex"><a id="f" style="display:block">a <span></span> b</a></div>
            <div id="out"></div>
            <script>
                const width = (id) => document.getElementById(id).getBoundingClientRect().width;
                const near = (a, b) => Math.abs(a - b) < 0.05;
                document.getElementById("out").textContent = [
                    near(width("a"), width("word")),
                    near(width("b"), width("word")),
                    near(width("c"), width("pair")),
                    near(width("d"), width("pair")),
                    near(width("e"), width("pair")),
                    near(width("f"), width("pair")),
                ].join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "true true true true true true");
    }

    #[test]
    fn word_spacing_widens_each_space_in_lines_and_intrinsic_sizes() {
        let html = r##"<!doctype html><html><body style="margin:0;font:16px sans-serif">
            <div><span id="plain">a b&nbsp;c</span></div>
            <div style="word-spacing:10px"><span id="spaced">a b&nbsp;c</span></div>
            <div style="word-spacing:10px"><span id="block" style="display:inline-block">a b&nbsp;c</span></div>
            <div style="word-spacing:10px;white-space:pre"><span id="pre">a  b</span></div>
            <div style="white-space:pre"><span id="pre0">a  b</span></div>
            <div style="word-spacing:1em;font-size:10px"><span id="em">x</span></div>
            <div><span id="code0">The <code>go</code> tool</span></div>
            <div><span id="left0"><span>a </span>b</span></div>
            <div><span id="left"><span style="word-spacing:10px">a </span>b</span></div>
            <div><span id="code">The <code style="word-spacing:-3px">go</code> tool</span></div>
            <div id="out"></div>
            <script>
                const width = (id) => document.getElementById(id).getBoundingClientRect().width;
                const height = (id) => document.getElementById(id).getBoundingClientRect().height;
                document.getElementById("out").textContent = [
                    Math.round(width("spaced") - width("plain")),
                    Math.round(width("block") - width("plain")),
                    Math.round(height("block") / height("plain")),
                    Math.round(width("pre") - width("pre0")),
                    getComputedStyle(document.getElementById("em")).wordSpacing,
                    Math.round(width("code") - width("code0")),
                    Math.round(width("left") - width("left0")),
                ].join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "20 20 1 20 10px 0 10");
    }

    #[test]
    fn a_selection_reads_as_its_rendered_text() {
        let html = r##"<!doctype html><html><body>
            <div id="a">alpha <b>bravo</b>   charlie<br>delta<span style="display: none">hidden</span></div>
            <p id="p1">para one</p><p id="p2">para two</p>
            <div inert>inert text</div>
            <pre id="pr">pre  kept
line</pre>
            <div id="out"></div>
            <script>
                const seen = [], selection = getSelection();
                const text = (id) => document.getElementById(id).firstChild;
                const read = (startNode, start, endNode, end) => {
                    const range = new Range();
                    range.setStart(startNode, start);
                    range.setEnd(endNode, end);
                    selection.removeAllRanges();
                    selection.addRange(range);
                    seen.push(JSON.stringify(selection.toString()));
                    return range;
                };
                read(text("a"), 2, text("a"), 5);
                const wide = read(text("a"), 0, text("p2"), 4);
                seen.push(JSON.stringify(wide.toString()));
                read(text("p2"), 5, text("pr"), 6);
                selection.removeAllRanges();
                document.getElementById("out").textContent = seen.join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            r#""pha" "alpha bravo charlie\ndelta\npara one\n\npara" "alpha bravo   charliedeltahidden\n            para onepara" "two\n\npre  k""#
        );
    }

    #[test]
    fn inert_content_takes_no_focus_and_no_pointer() {
        let html = r##"<!doctype html><html><body style="margin: 0">
            <div inert><button id="b" style="display: block; width: 60px; height: 30px">b</button></div>
            <button id="c" style="display: block; width: 60px; height: 30px">c</button>
            <dialog id="d"><button id="e">e</button></dialog>
            <div id="out"></div>
            <script>
                const seen = [];
                const b = document.getElementById("b"), c = document.getElementById("c");
                b.addEventListener("click", () => seen.push("clicked b"));
                document.body.addEventListener("click", (event) => seen.push("clicked " + event.target.localName));
                b.focus();
                seen.push(document.activeElement.localName, document.elementFromPoint(10, 10).localName);
                seen.push(document.elementsFromPoint(10, 10).map((node) => node.localName).join("/"));
                document.getElementById("d").showModal();
                c.focus();
                seen.push(document.activeElement.id);
                document.getElementById("d").close();
                c.focus();
                seen.push(document.activeElement.id);
                globalThis.seen = seen;
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        host.input(InputEvent::Click { x: 10.0, y: 10.0 }).unwrap();
        host.browser_mut()
            .evaluate_script(r#"document.getElementById("out").textContent = seen.join(" ")"#)
            .unwrap();
        assert_eq!(
            text_of(&mut host, "out"),
            "body body body/html e c clicked body"
        );
    }

    #[test]
    fn a_mouse_event_measures_its_offset_from_the_target_padding_edge() {
        let html = r##"<!doctype html><html><body style="margin: 0">
            <div id="t" style="margin: 30px 0 0 50px; padding: 5px; border: 3px solid; width: 100px; height: 50px"></div>
            <svg id="s" width="300" height="150" style="display: block; margin-left: 40px; border: 4px solid; padding: 6px"><rect id="r" x="50" y="30" width="100" height="60" /></svg>
            <div id="z" style="margin-left: 40px; width: 100px; height: 50px; border: 2px solid; transform: scale(2); transform-origin: 0 0"></div>
            <div id="out"></div>
            <script>
                const seen = [];
                const t = document.getElementById("t");
                const e = new MouseEvent("mousemove", { clientX: 70, clientY: 60 });
                seen.push(e.offsetX);
                for (const id of ["t", "r", "z"]) {
                    const target = document.getElementById(id);
                    const box = target.getBoundingClientRect();
                    target.addEventListener("mousemove", (e) => seen.push(e.offsetX, e.offsetY));
                    target.dispatchEvent(id == "t" ? e : new MouseEvent("mousemove", { clientX: box.x + box.width / 2, clientY: box.y + box.height / 2 }));
                }
                document.getElementById("out").textContent = seen.join(" ");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "70 17 27 106 66 50 25");
    }

    #[test]
    fn inline_style_values_read_back_in_their_specified_form() {
        let html = r##"<!doctype html><html><body>
            <div id="d"></div><div id="out"></div>
            <script>
                const d = document.getElementById("d");
                d.style.transform = "translate( 40px ,60px )  scale(1)";
                d.style.color = "rgba(0,0,0,.5)";
                d.style.fontFamily = '"Times  New",serif';
                d.style.backgroundImage = "url(a,b.png)";
                d.style.setProperty("--x", "a,b  ( c )");
                document.getElementById("out").textContent = [d.style.transform, d.style.color, d.style.fontFamily, d.style.backgroundImage, d.style.getPropertyValue("--x"), d.getAttribute("style")].join("|");
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "translate(40px, 60px) scale(1)|rgba(0, 0, 0, 0.5)|\"Times  New\", serif|url(\"a,b.png\")|a,b  ( c )|transform: translate(40px, 60px) scale(1); color: rgba(0, 0, 0, 0.5); font-family: \"Times  New\", serif; background-image: url(\"a,b.png\"); --x: a,b  ( c );"
        );
    }

    #[test]
    fn a_fieldset_places_its_absolute_children_below_its_legend() {
        let html = r##"<!doctype html><html><body>
            <style>fieldset { position: relative; width: 200px } legend div { width: 40px; height: 20px } i { position: absolute; top: 0; left: 0; width: 5px; height: 5px }</style>
            <fieldset id="a"><legend><div></div></legend><i></i></fieldset>
            <fieldset id="b" style="display: flex"><legend><div></div></legend><i></i><b>x</b></fieldset>
            <fieldset id="c" style="height: 60px"><legend><div></div></legend><i></i></fieldset>
            <fieldset id="d" style="columns: 2"><legend><div></div></legend>x</fieldset>
            <div id="out"></div>
            <script>
                document.getElementById("out").textContent = [..."abc"]
                    .map((id) => document.querySelector(`#${id} i`).getBoundingClientRect().y - document.getElementById(id).getBoundingClientRect().y)
                    .join(" ") + " " + document.querySelectorAll("#d legend").length;
            </script>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "20 20 20 1");
    }

    #[test]
    fn a_fieldset_holds_its_legend_in_its_top_border() {
        let html = r#"<!doctype html><html><body>
            <style>fieldset { width: 200px } legend div, .c { width: 40px; height: 20px } .c { height: 10px }</style>
            <fieldset id="a"><legend><div></div></legend><div class="c"></div></fieldset>
            <fieldset id="b" style="border-top: 30px solid"><legend><div></div></legend><div class="c"></div></fieldset>
            <fieldset id="c" style="height: 100px"><legend><div></div></legend><div class="c"></div></fieldset>
            <fieldset id="d" style="display: flex"><legend><div></div></legend><div class="c"></div></fieldset>
            <fieldset id="e"><legend style="margin-left: auto"><div></div></legend><div class="c"></div></fieldset>
            <div id="out"></div>
            <script>
                const round = (n) => Math.round(n * 10) / 10;
                document.getElementById("out").textContent = [..."abcde"]
                    .map((id) => {
                        const set = document.getElementById(id).getBoundingClientRect();
                        const legend = document.querySelector(`#${id} legend`).getBoundingClientRect();
                        const content = document.querySelector(`#${id} .c`).getBoundingClientRect();
                        return [set.height, legend.y - set.y, legend.x - set.x, legend.width, content.y - set.y].map(round).join(" ");
                    })
                    .join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "47.6 0 14 44 25.6,57.6 5 14 44 35.6,119.6 0 14 44 25.6,47.6 0 14 44 25.6,47.6 0 170 44 25.6"
        );
    }

    #[test]
    fn an_inline_box_reports_its_computed_width_and_height() {
        let html = r#"<!doctype html><html><body>
            <b id="a" style="width: 5px; height: 7px">bold</b><span id="b">text</span>
            <span id="c" style="width: 50%">t</span>
            <div style="display: flex"><span id="d" style="width: 30px">flex</span></div>
            <span id="e" style="float: left; width: 8px">fl</span>
            <div id="out"></div>
            <script>
                document.getElementById("out").textContent = [..."abcde"]
                    .map((id) => {
                        const style = getComputedStyle(document.getElementById(id));
                        return style.width + " " + style.height;
                    })
                    .join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        let out = text_of(&mut host, "out");
        // width and height do not apply to an inline box, so it reads them as declared
        assert!(out.starts_with("5px 7px,auto auto,50% auto,30px "), "{out}");
        assert!(out.contains(",8px "), "{out}");
    }

    #[test]
    fn cq_units_in_anchored_target_inside_query_container() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #c {
                position: relative;
                container-type: size;
                width: 200px;
                height: 100px;
            }
            #a {
                anchor-name: --a;
                position: absolute;
                left: 20px;
                top: 10px;
                width: 40px;
                height: 30px;
            }
            #t {
                position: absolute;
                position-anchor: --a;
                left: calc(anchor(right) + 10cqw);
                top: anchor(top);
                margin-top: 10cqh;
                width: 25cqw;
                height: 20px;
            }
        </style></head><body>
            <div id="c"><div id="a"></div><div id="t"></div></div>
            <div id="out"></div>
            <script>
                const b = document.getElementById("t").getBoundingClientRect();
                document.getElementById("out").textContent =
                    `${Math.round(b.left)},${Math.round(b.top)},${Math.round(b.width)}`;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // left = 60 + 20 = 80, top = 10 + 10 = 20, width = 50
        assert_eq!(text_of(&mut host, "out"), "80,20,50");
    }
}

mod anchor_positioning_completion {
    use super::*;

    #[test]
    fn anchor_size_in_margin_shorthand_longhands_and_logical_margins() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #cb { position: relative; width: 360px; height: 240px; }
            #a {
                anchor-name: --a;
                position: absolute;
                left: 20px;
                top: 10px;
                width: 60px;
                height: 40px;
            }
            #t1 {
                position: absolute;
                position-anchor: --a;
                left: anchor(left);
                top: anchor(top);
                margin-left: anchor-size(width);
                margin-top: calc(anchor-size(height) / 2);
                width: 30px;
                height: 20px;
            }
            #t2 {
                position: absolute;
                position-anchor: --a;
                left: anchor(left);
                top: anchor(top);
                margin: anchor-size(height) 0 0 calc(anchor-size(width) + 10px);
                width: 30px;
                height: 20px;
            }
            #t3 {
                position: absolute;
                position-anchor: --a;
                left: anchor(left);
                top: anchor(bottom);
                margin-inline-start: anchor-size(inline);
                width: 30px;
                height: 20px;
            }
        </style></head><body>
            <div id="cb">
                <div id="a"></div>
                <div id="t1"></div>
                <div id="t2"></div>
                <div id="t3"></div>
            </div>
            <div id="out"></div>
            <script>
                const pos = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.left)}:${Math.round(b.top)}`;
                };
                document.getElementById("out").textContent = [
                    pos("t1"),
                    pos("t2"),
                    pos("t3"),
                    CSS.supports("margin-left", "anchor-size(width)"),
                    CSS.supports("margin-left", "anchor(left)")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "80:30,90:50,80:50,true,false");
    }

    #[test]
    fn anchor_size_self_inline_and_self_block_in_vertical_writing_mode() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #cb { position: relative; width: 320px; height: 240px; }
            #a {
                anchor-name: --a;
                position: absolute;
                left: 10px;
                top: 10px;
                width: 100px;
                height: 40px;
            }
            #t {
                position: absolute;
                position-anchor: --a;
                writing-mode: vertical-rl;
                left: 120px;
                top: 10px;
                width: anchor-size(self-inline);
                height: anchor-size(self-block);
                margin-left: anchor-size(inline);
            }
        </style></head><body>
            <div id="cb"><div id="a"></div><div id="t"></div></div>
            <div id="out"></div>
            <script>
                const b = document.getElementById("t").getBoundingClientRect();
                document.getElementById("out").textContent =
                    `${Math.round(b.left)},${Math.round(b.width)},${Math.round(b.height)}`;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // self-inline=40 (vertical), self-block=100 (horizontal), cb inline=100 -> left=220
        assert_eq!(text_of(&mut host, "out"), "220,40,100");
    }

    #[test]
    fn position_try_rule_resolves_var_and_anchor_size_margin() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #cb { position: relative; width: 300px; height: 200px; --gap: 12px; }
            #a {
                anchor-name: --a;
                position: absolute;
                left: 40px;
                top: 10px;
                width: 50px;
                height: 30px;
            }
            @position-try --below {
                bottom: auto;
                top: calc(anchor(bottom) + var(--gap, 4px));
                margin-left: anchor-size(width);
            }
            #t {
                position: absolute;
                position-anchor: --a;
                left: anchor(left);
                bottom: anchor(top);
                width: 40px;
                height: 40px;
                position-try-fallbacks: --below;
            }
        </style></head><body>
            <div id="cb"><div id="a"></div><div id="t"></div></div>
            <div id="out"></div>
            <script>
                const b = document.getElementById("t").getBoundingClientRect();
                document.getElementById("out").textContent =
                    `${Math.round(b.left)},${Math.round(b.top)}`;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // primary overflows top (y=-30), falls back to --below: left=40+50=90, top=40+12=52
        assert_eq!(text_of(&mut host, "out"), "90,52");
    }

    #[test]
    fn position_try_flip_tactics_flip_margin_anchor_size_expressions() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #cb { position: relative; width: 300px; height: 200px; }
            #a {
                anchor-name: --a;
                position: absolute;
                left: 40px;
                top: 150px;
                width: 50px;
                height: 20px;
            }
            #t {
                position: absolute;
                position-anchor: --a;
                left: anchor(left);
                top: anchor(bottom);
                margin-top: anchor-size(height);
                width: 40px;
                height: 40px;
                position-try-fallbacks: flip-block;
            }
        </style></head><body>
            <div id="cb"><div id="a"></div><div id="t"></div></div>
            <div id="out"></div>
            <script>
                const b = document.getElementById("t").getBoundingClientRect();
                document.getElementById("out").textContent =
                    `${Math.round(b.left)},${Math.round(b.top)},${Math.round(b.bottom)}`;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // primary overflows bottom (170+20+40=230 > 200), flip-block flips margin-top to margin-bottom: bottom=150-20=130, top=90
        assert_eq!(text_of(&mut host, "out"), "40,90,130");
    }

    #[test]
    fn popover_and_dialog_top_layer_position_area_zeroes_ua_auto_margins() {
        let html = r#"<!doctype html><html><head><style>
            * { box-sizing: border-box; }
            body { margin: 0; padding: 0; }
            #btn {
                anchor-name: --btn;
                position: absolute;
                left: 50px;
                top: 40px;
                width: 80px;
                height: 30px;
            }
            #pop {
                position-anchor: --btn;
                position-area: bottom center;
                width: 40px;
                height: 20px;
                padding: 0;
                border: 0;
            }
            #dlg {
                position-anchor: --btn;
                position-area: right center;
                width: 30px;
                height: 20px;
                max-width: none;
                max-height: none;
                padding: 0;
                border: 0;
            }
        </style></head><body>
            <div id="btn"></div>
            <div id="pop" popover></div>
            <dialog id="dlg"></dialog>
            <div id="out"></div>
            <script>
                document.getElementById("pop").showPopover();
                document.getElementById("dlg").showModal();
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.left)}:${Math.round(b.top)}`;
                };
                document.getElementById("out").textContent = [r("pop"), r("dlg")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // ua margin: auto resolves to 0 under position-area: pop below center (70,70), dlg right center (130,45)
        assert_eq!(text_of(&mut host, "out"), "70:70,130:45");
    }

    #[test]
    fn position_visibility_anchors_visible_hides_when_anchor_visibility_hidden() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #a {
                anchor-name: --a;
                position: absolute;
                left: 20px;
                top: 20px;
                width: 40px;
                height: 30px;
                visibility: hidden;
            }
            #t {
                position: absolute;
                position-anchor: --a;
                left: anchor(right);
                top: anchor(top);
                width: 50px;
                height: 50px;
                background: #ff0000;
                position-visibility: anchors-visible;
            }
        </style></head><body>
            <div id="a"></div>
            <div id="t"></div>
            <button id="snap">s</button>
            <script>
                document.getElementById("snap").addEventListener("click", () => {
                    document.getElementById("a").style.visibility = "visible";
                });
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let c0 = render_frame(&mut host);
        // target at (60..110, 20..70) is hidden while anchor has visibility: hidden
        assert_eq!(&pixel_at(&c0, 80, 40)[..3], &[255, 255, 255]);

        snap(&mut host);
        let c1 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c1, 80, 40)[..3], &[255, 0, 0]);
    }

    #[test]
    fn position_visibility_anchors_visible_single_axis_overflow_clip_and_scroll() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #clipx {
                position: relative;
                left: 20px;
                top: 50px;
                width: 80px;
                height: 60px;
                overflow-x: clip;
                overflow-y: visible;
            }
            #ax_out {
                anchor-name: --xout;
                position: absolute;
                left: 120px;
                top: 10px;
                width: 20px;
                height: 20px;
            }
            #ay_out {
                anchor-name: --yout;
                position: absolute;
                left: 10px;
                top: 90px;
                width: 20px;
                height: 20px;
            }
            #tx {
                position: absolute;
                position-anchor: --xout;
                left: 200px;
                top: 20px;
                width: 40px;
                height: 40px;
                background: #ff0000;
                position-visibility: anchors-visible;
            }
            #ty {
                position: absolute;
                position-anchor: --yout;
                left: 260px;
                top: 20px;
                width: 40px;
                height: 40px;
                background: #0000ff;
                position-visibility: anchors-visible;
            }
        </style></head><body>
            <div id="clipx">
                <div id="ax_out"></div>
                <div id="ay_out"></div>
            </div>
            <div id="tx"></div>
            <div id="ty"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // --xout is clipped by overflow-x: clip so #tx hides; --yout overflows only visible y so #ty paints
        assert_eq!(&pixel_at(&canvas, 220, 40)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 280, 40)[..3], &[0, 0, 255]);
    }

    #[test]
    fn position_visibility_anchors_visible_chained_hidden_anchor_propagation() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #a {
                anchor-name: --a;
                position: absolute;
                left: 20px;
                top: 20px;
                width: 30px;
                height: 30px;
                visibility: hidden;
            }
            #b {
                anchor-name: --b;
                position: absolute;
                position-anchor: --a;
                left: 80px;
                top: 20px;
                width: 40px;
                height: 40px;
                background: #00aa00;
                position-visibility: anchors-visible;
            }
            #c {
                position: absolute;
                position-anchor: --b;
                left: 150px;
                top: 20px;
                width: 40px;
                height: 40px;
                background: #0000ff;
                position-visibility: anchors-visible;
            }
        </style></head><body>
            <div id="a"></div>
            <div id="b"></div>
            <div id="c"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // hidden #a hides #b which in turn hides chained #c
        assert_eq!(&pixel_at(&canvas, 100, 40)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 170, 40)[..3], &[255, 255, 255]);
    }

    #[test]
    fn position_visibility_no_overflow_with_position_try_fallbacks() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #cb1 { position: relative; width: 160px; height: 120px; }
            #a1 { anchor-name: --a1; position: absolute; left: 20px; top: 90px; width: 40px; height: 20px; }
            #t1 {
                position: absolute;
                position-anchor: --a1;
                left: anchor(left);
                top: anchor(bottom);
                width: 40px;
                height: 40px;
                background: #00aa00;
                position-try-fallbacks: flip-block;
                position-visibility: no-overflow;
            }
            #cb2 { position: relative; width: 160px; height: 70px; margin-top: 20px; }
            #a2 { anchor-name: --a2; position: absolute; left: 20px; top: 25px; width: 40px; height: 20px; }
            #t2 {
                position: absolute;
                position-anchor: --a2;
                left: anchor(left);
                top: anchor(bottom);
                width: 40px;
                height: 40px;
                background: #ff0000;
                position-try-fallbacks: flip-block;
                position-visibility: no-overflow;
            }
        </style></head><body>
            <div id="cb1"><div id="a1"></div><div id="t1"></div></div>
            <div id="cb2"><div id="a2"></div><div id="t2"></div></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // #t1 fits after flip-block at y=50..90 -> paints green; #t2 overflows both below and above -> hidden
        assert_eq!(&pixel_at(&canvas, 40, 70)[..3], &[0, 170, 0]);
        for y in 120..220 {
            assert_ne!(
                &pixel_at(&canvas, 40, y)[..3],
                &[255, 0, 0],
                "overflowing #t2 must stay hidden at y={y}"
            );
        }
    }
}

mod css_values_4_math_and_subgrid_polish {
    use super::*;

    #[test]
    fn math_round_all_four_strategies_negative_ties_and_dynamic() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #wrap { width: 200px; }
            .b { height: 10px; }
            #r1 { width: round(nearest, 15px, 10px); }
            #r2 { width: calc(round(nearest, -15px, 10px) * -1); }
            #r3 { width: round(up, 11px, 10px); }
            #r4 { width: round(down, 19px, 10px); }
            #r5 { width: calc(round(to-zero, -19px, 10px) * -1); }
            #r6 { width: round(15px, 10px); }
            #r7 { width: calc(round(2.5) * 10px); }
            #r8 { width: round(up, 25%, 30px); }
        </style></head><body>
            <div id="wrap">
                <div id="r1" class="b"></div>
                <div id="r2" class="b"></div>
                <div id="r3" class="b"></div>
                <div id="r4" class="b"></div>
                <div id="r5" class="b"></div>
                <div id="r6" class="b"></div>
                <div id="r7" class="b"></div>
                <div id="r8" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("r1"), w("r2"), w("r3"), w("r4"), w("r5"), w("r6"), w("r7"), w("r8")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // nearest breaks ties toward +infinity: round(nearest, -15px, 10px) == -10px
        assert_eq!(text_of(&mut host, "out"), "20,10,20,10,10,20,30,60");
    }

    #[test]
    fn math_mod_and_rem_sign_rules_dynamic_and_zero_rejection() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #wrap { width: 200px; }
            .b { width: 77px; height: 10px; }
            #m1 { width: calc(mod(18px, 5px) * 10); }
            #m2 { width: calc(mod(-18px, 5px) * 10); }
            #m3 { width: calc(rem(18px, 5px) * 10); }
            #m4 { width: calc(rem(-18px, 5px) * -10); }
            #m5 { width: mod(50%, 30px); }
            #bad1 { width: mod(10px, 0px); }
            #bad2 { width: rem(10px, 0px); }
        </style></head><body>
            <div id="wrap">
                <div id="m1" class="b"></div>
                <div id="m2" class="b"></div>
                <div id="m3" class="b"></div>
                <div id="m4" class="b"></div>
                <div id="m5" class="b"></div>
                <div id="bad1" class="b"></div>
                <div id="bad2" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("m1"), w("m2"), w("m3"), w("m4"), w("m5"), w("bad1"), w("bad2")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // mod(-18,5)=2, rem(-18,5)=-3, 50% of 200 is 100 mod 30 = 10, a zero divisor gives nan, which is 0
        assert_eq!(text_of(&mut host, "out"), "30,20,30,30,10,0,0");
    }

    #[test]
    fn math_trigonometric_functions_and_constants_lengths_and_gradients() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            .b { height: 10px; }
            #t1 { width: calc(sin(30deg) * 100px); }
            #t2 { width: calc(cos(60deg) * 100px); }
            #t3 { width: calc(tan(45deg) * 40px); }
            #t4 { width: calc(sin(pi / 2) * 80px); }
            #t5 { width: calc(asin(0.5) / 1deg * 1px); }
            #t6 { width: calc(acos(0.5) / 1deg * 1px); }
            #t7 { width: calc(atan(1) / 1deg * 1px); }
            #t8 { width: calc(atan2(1, 1) / 1deg * 1px); }
            #t9 { width: calc(atan(infinity) / 1deg * 1px); }
            #grad {
                width: 100px;
                height: 30px;
                background: linear-gradient(atan2(1, 0), #ff0000 0%, #0000ff 100%);
            }
        </style></head><body>
            <div id="t1" class="b"></div>
            <div id="t2" class="b"></div>
            <div id="t3" class="b"></div>
            <div id="t4" class="b"></div>
            <div id="t5" class="b"></div>
            <div id="t6" class="b"></div>
            <div id="t7" class="b"></div>
            <div id="t8" class="b"></div>
            <div id="t9" class="b"></div>
            <div id="grad"></div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("t1"), w("t2"), w("t3"), w("t4"), w("t5"), w("t6"), w("t7"), w("t8"), w("t9")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "50,50,40,80,30,60,45,45,90");
        // atan2(1, 0) == 90deg -> left edge red, right edge blue at y=105
        let left_px = pixel_at(&canvas, 4, 105);
        let right_px = pixel_at(&canvas, 95, 105);
        assert!(
            left_px[0] > 220 && left_px[2] < 35,
            "left grad: {left_px:?}"
        );
        assert!(
            right_px[2] > 220 && right_px[0] < 35,
            "right grad: {right_px:?}"
        );
    }

    #[test]
    fn math_exponential_pow_sqrt_hypot_log_exp_static_and_dynamic() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #wrap { width: 200px; }
            .b { height: 10px; }
            #e1 { width: calc(pow(2, 5) * 1px); }
            #e2 { width: calc(sqrt(81) * 10px); }
            #e3 { width: hypot(30px, 40px); }
            #e4 { width: hypot(30px, 40px, 120px); }
            #e5 { width: hypot(30%, 40%); }
            #e6 { width: calc(log(e) * 50px); }
            #e7 { width: calc(log(8, 2) * 20px); }
            #e8 { width: calc(exp(0) * 45px); }
        </style></head><body>
            <div id="wrap">
                <div id="e1" class="b"></div>
                <div id="e2" class="b"></div>
                <div id="e3" class="b"></div>
                <div id="e4" class="b"></div>
                <div id="e5" class="b"></div>
                <div id="e6" class="b"></div>
                <div id="e7" class="b"></div>
                <div id="e8" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("e1"), w("e2"), w("e3"), w("e4"), w("e5"), w("e6"), w("e7"), w("e8")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "32,90,50,130,100,50,60,45");
    }

    #[test]
    fn math_abs_sign_multi_arg_min_max_nested_calc_and_inverted_clamp() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #wrap { width: 200px; }
            .b { height: 10px; }
            #a1 { width: abs(-42px); }
            #a2 { width: abs(25% - 80px); }
            #a3 { width: calc(sign(-5px) * -25px); }
            #a4 { width: calc((sign(25% - 80px) + 2) * 20px); }
            #a5 { width: min(90px, 30%, 50px); }
            #a6 { width: max(10px, 15%, 45px); }
            #a7 { width: calc(10px + min(25%, 40px)); }
            #a8 { width: clamp(80px, 50px, 40px); }
        </style></head><body>
            <div id="wrap">
                <div id="a1" class="b"></div>
                <div id="a2" class="b"></div>
                <div id="a3" class="b"></div>
                <div id="a4" class="b"></div>
                <div id="a5" class="b"></div>
                <div id="a6" class="b"></div>
                <div id="a7" class="b"></div>
                <div id="a8" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [
                    w("a1"), w("a2"), w("a3"), w("a4"), w("a5"), w("a6"), w("a7"), w("a8")
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // inverted clamp(80px, 50px, 40px) resolves max(80, min(50, 40)) = 80 per css values 4
        assert_eq!(text_of(&mut host, "out"), "42,30,25,20,50,45,50,80");
    }

    #[test]
    fn math_in_numbers_integers_opacity_line_height_aspect_ratio_and_columns() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #op { width: 40px; height: 40px; background: #ff0000; opacity: calc(50% + 0%); }
            #stack { position: relative; width: 40px; height: 40px; }
            #z1 { position: absolute; inset: 0; z-index: calc(2 + 3); background: #00aa00; }
            #z2 { position: absolute; inset: 0; z-index: 4; background: #0000ff; }
            #flex { display: flex; width: 150px; }
            #f1 { order: 0; flex-grow: 1; height: 20px; }
            #f2 { order: round(nearest, -1.5); flex-grow: pow(2, 1); height: 20px; }
            #ar { width: 120px; aspect-ratio: calc(8 * 2) / calc(2 * 4); }
            #lh { font-size: 20px; line-height: round(up, 1.2, 0.5); }
            #cols { width: 200px; column-count: round(up, 1.2); column-gap: 0; }
            #cols div { height: 20px; break-inside: avoid; }
        </style></head><body>
            <div id="op"></div>
            <div id="stack"><div id="z1"></div><div id="z2"></div></div>
            <div id="flex"><div id="f1"></div><div id="f2"></div></div>
            <div id="ar"></div>
            <div id="lh">A</div>
            <div id="cols"><div></div><div></div></div>
            <div id="out"></div>
            <script>
                const r = id => document.getElementById(id).getBoundingClientRect();
                document.getElementById("out").textContent = [
                    Math.round(r("f2").left),
                    Math.round(r("f2").width),
                    Math.round(r("f1").width),
                    Math.round(r("ar").height),
                    Math.round(r("lh").height),
                    Math.round(r("cols").height)
                ].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        let op_px = pixel_at(&canvas, 20, 20);
        assert!(
            op_px[0] > 240 && op_px[1] > 110 && op_px[1] < 145,
            "50% opacity red over white: {op_px:?}"
        );
        // z-index calc(2+3)=5 paints green over z-index 4 blue
        assert_eq!(&pixel_at(&canvas, 20, 60)[..3], &[0, 170, 0]);
        // f2 order=-1 left=0 grow=2 width=100, f1 width=50, ar 2:1 height=60, lh 1.5*20=30, 2 cols height=20
        assert_eq!(text_of(&mut host, "out"), "0,100,50,60,30,20");
    }

    #[test]
    fn math_in_colors_legacy_modern_and_relative_color_syntax() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            .s { width: 40px; height: 30px; }
            #c1 { background: rgb(round(nearest, 127.6, 1) calc(sin(30deg) * 200) hypot(30, 40)); }
            #c2 { background: rgb(calc(mod(-18, 5) * 50), calc(rem(18, 5) * 40), calc(exp(0) * 10)); }
            #c3 { background: hsl(atan2(1, 0) 100% 50%); }
            #c4 { background: rgb(from rgb(100 100 100) round(up, calc(r + 1), 50) calc(log(8, 2) * 50) hypot(30, 40)); }
        </style></head><body>
            <div id="c1" class="s"></div>
            <div id="c2" class="s"></div>
            <div id="c3" class="s"></div>
            <div id="c4" class="s"></div>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        assert_eq!(&pixel_at(&canvas, 20, 15)[..3], &[128, 100, 50]);
        assert_eq!(&pixel_at(&canvas, 20, 45)[..3], &[100, 120, 10]);
        // hsl(90deg 100% 50%) == rgb(128, 255, 0)
        let p3 = pixel_at(&canvas, 20, 75);
        assert!(
            (126..=129).contains(&p3[0]) && p3[1] == 255 && p3[2] == 0,
            "hsl atan2(1,0): {p3:?}"
        );
        assert_eq!(&pixel_at(&canvas, 20, 105)[..3], &[150, 150, 50]);
    }

    #[test]
    fn math_in_transforms_filters_and_individual_transform_properties() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #t1 {
                width: 20px;
                height: 20px;
                transform-origin: 0 0;
                transform: translateX(round(up, 15px, 10px)) scale(sqrt(4));
            }
            #t2 {
                position: absolute;
                left: 100px;
                top: 20px;
                width: 40px;
                height: 10px;
                transform-origin: 0 0;
                transform: rotate(atan2(1, 0));
            }
            #t3 {
                position: absolute;
                left: 10px;
                top: 80px;
                width: 20px;
                height: 20px;
                transform-origin: 0 0;
                translate: calc(10px + 20px) round(down, 29px, 10px);
                scale: pow(2, 1) calc(3 / 2);
            }
            #flt {
                position: absolute;
                left: 200px;
                top: 20px;
                width: 40px;
                height: 40px;
                background: #ff0000;
                filter: brightness(calc(0.5 + 0.5)) hue-rotate(calc(120deg * 1));
            }
        </style></head><body>
            <div id="t1"></div>
            <div id="t2"></div>
            <div id="t3"></div>
            <div id="flt"></div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.left)}:${Math.round(b.top)}:${Math.round(b.width)}:${Math.round(b.height)}`;
                };
                document.getElementById("out").textContent = [r("t1"), r("t2"), r("t3")].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // t1 shifted +20 and scaled 2x -> 20:0:40:40; t2 rotated 90deg -> 90:20:10:40; t3 translate(30,20) scale(2,1.5) -> 40:100:40:30
        assert_eq!(
            text_of(&mut host, "out"),
            "20:0:40:40,90:20:10:40,40:100:40:30"
        );
        // red hue-rotated +120deg becomes predominantly green
        let fp = pixel_at(&canvas, 220, 40);
        assert!(fp[1] > fp[0] && fp[1] > 100, "hue-rotate +120deg: {fp:?}");
    }

    #[test]
    fn math_in_grid_tracks_repeat_flex_placements_and_subgrid_gap() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #g {
                display: grid;
                width: 256px;
                grid-template-columns: repeat(round(nearest, 2.6), minmax(round(up, 35px, 10px), 1fr));
                column-gap: round(up, 5px, 4px);
            }
            #span_item { grid-column: calc(4 / 2) / span calc(1 + 1); height: 20px; }
            #sub {
                grid-column: 1 / span 3;
                display: grid;
                grid-template-columns: subgrid;
                column-gap: round(down, 19px, 10px);
            }
            .c { height: 20px; }
        </style></head><body>
            <div id="g">
                <div id="span_item"></div>
                <div id="sub">
                    <div id="s1" class="c"></div>
                    <div id="s2" class="c"></div>
                    <div id="s3" class="c"></div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return `${Math.round(b.left)}:${Math.round(b.width)}`;
                };
                const subGap = Math.round(
                    document.getElementById("s2").getBoundingClientRect().left
                    - document.getElementById("s1").getBoundingClientRect().right
                );
                document.getElementById("out").textContent = [r("span_item"), r("s1"), r("s3"), subGap].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // 3 equal 80px tracks inside 256px with 8px gap -> span 2..4 is 88:168, subgrid gap=10 shrinks outer tracks to 79
        assert_eq!(text_of(&mut host, "out"), "88:168,0:79,177:79,10");
    }

    #[test]
    fn subgrid_with_cq_units_and_style_container_query_override() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #wrap {
                container-type: inline-size;
                width: 200px;
                --dense: yes;
            }
            #grid {
                display: grid;
                grid-template-columns: 20cqw 30cqw 50cqw;
                column-gap: 12px;
            }
            #sub {
                grid-column: 1 / span 3;
                display: grid;
                grid-template-columns: subgrid;
                column-gap: 12px;
            }
            @container style(--dense: yes) {
                #sub { column-gap: 4px; }
            }
            .c { height: 20px; }
        </style></head><body>
            <div id="wrap">
                <div id="grid">
                    <div id="sub">
                        <div id="a" class="c"></div>
                        <div id="b" class="c"></div>
                        <div id="c" class="c"></div>
                    </div>
                </div>
            </div>
            <div id="out"></div>
            <script>
                const gap = Math.round(
                    document.getElementById("b").getBoundingClientRect().left
                    - document.getElementById("a").getBoundingClientRect().right
                );
                const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                document.getElementById("out").textContent = [w("a"), w("b"), w("c"), gap].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // parent tracks 40, 60, 100 with 12px gap; subgrid shrinks gap to 4px (+4px on each adjacent edge)
        assert_eq!(text_of(&mut host, "out"), "44,68,104,4");
    }

    #[test]
    fn css_supports_values_4_math_cq_units_and_invalid_syntax_rejection() {
        let html = r#"<!doctype html><html><body>
            <div id="out"></div>
            <script>
                const checks = [
                    CSS.supports("width", "round(up, 15px, 10px)"),
                    CSS.supports("width", "mod(100px, 30px)"),
                    CSS.supports("width", "hypot(30px, 40px)"),
                    CSS.supports("width", "10cqw"),
                    CSS.supports("width", "10cqmin"),
                    CSS.supports("transform", "rotate(atan2(1, 1))"),
                    CSS.supports("aspect-ratio", "calc(16 / 1) / calc(9 / 1)"),
                    CSS.supports("width", "calc(10px+20px)"),
                    CSS.supports("width", "mod(10px, 0px)"),
                    CSS.supports("width", "sin(30deg)"),
                    CSS.supports("transform", "rotate(10px)")
                ];
                document.getElementById("out").textContent = checks.join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "true,true,true,true,true,true,true,false,true,false,false"
        );
    }

    #[test]
    fn math_adversarial_deep_nesting_nan_and_infinity_safety() {
        let mut deep = String::from("10px");
        for _ in 0..90 {
            deep = format!("calc({deep})");
        }
        let html = format!(
            r#"<!doctype html><html><head><style>
                * {{ margin: 0; padding: 0; box-sizing: border-box; }}
                .b {{ width: 64px; height: 10px; }}
                #deep {{ width: {deep}; }}
                #inf {{ width: calc(1px / 0); }}
                #nan1 {{ width: calc(infinity * 0px); }}
                #nan2 {{ width: calc(nan * 10px); }}
                #dom1 {{ width: calc(log(-1) * 10px); }}
                #dom2 {{ width: calc(sqrt(-4) * 10px); }}
                #dom3 {{ width: calc(asin(2) / 1deg * 1px); }}
            </style></head><body>
                <div id="deep" class="b"></div>
                <div id="inf" class="b"></div>
                <div id="nan1" class="b"></div>
                <div id="nan2" class="b"></div>
                <div id="dom1" class="b"></div>
                <div id="dom2" class="b"></div>
                <div id="dom3" class="b"></div>
                <div id="out"></div>
                <script>
                    const w = id => Math.round(document.getElementById(id).getBoundingClientRect().width);
                    document.getElementById("out").textContent = [
                        w("deep"), w("inf"), w("nan1"), w("nan2"), w("dom1"), w("dom2"), w("dom3")
                    ].join(",");
                </script>
            </body></html>"#
        );

        let mut host = open_host(&html, VIEWPORT);
        let _ = render_frame(&mut host);
        // infinity is the most a length holds and nan is 0
        assert_eq!(text_of(&mut host, "out"), "10,33554428,0,0,0,0,0");
    }
}

mod css_motion_path_and_individual_transforms {
    use super::*;

    fn center_of(host: &mut EngineHost, id: &str) -> (f32, f32) {
        let raw = text_of(host, id);
        let mut parts = raw.trim().split(',');
        let x: f32 = parts.next().expect("cx").parse().expect("cx f32");
        let y: f32 = parts.next().expect("cy").parse().expect("cy f32");
        (x, y)
    }

    #[test]
    fn offset_path_svg_open_path_distance_clamping_and_auto_rotate() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #stage { position: relative; width: 300px; height: 200px; }
            .dot {
                position: absolute; left: 0; top: 0; width: 20px; height: 10px;
                offset-path: path("M 20 20 L 120 20 L 120 120");
                background: #ff0000;
            }
            #d_neg { offset-distance: -50%; offset-rotate: 0deg; }
            #d_mid { offset-distance: 75%; offset-rotate: auto; }
            #d_over { offset-distance: 150%; offset-rotate: 0deg; }
        </style></head><body>
            <div id="stage">
                <div id="d_neg" class="dot"></div>
                <div id="d_mid" class="dot"></div>
                <div id="d_over" class="dot"></div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return [b.left + b.width / 2, b.top + b.height / 2, b.width, b.height].map(Math.round).join(",");
                };
                document.getElementById("out").textContent = [r("d_neg"), r("d_mid"), r("d_over")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // open path clamps -50% -> (20,20) and 150% -> (120,120); 75% is down segment (120,70) rotated 90deg -> 10x20 bbox
        assert_eq!(
            text_of(&mut host, "out"),
            "20,20,20,10|120,70,10,20|120,120,20,10"
        );
        assert_eq!(&pixel_at(&canvas, 120, 70)[..3], &[255, 0, 0]);
    }

    #[test]
    fn offset_path_svg_closed_path_modulo_wrap_and_cubic_bezier() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #stage { position: relative; width: 300px; height: 240px; }
            .box { position: absolute; left: 0; top: 0; width: 20px; height: 20px; offset-rotate: 0deg; }
            #wrap_pos { offset-path: path("M 20 20 L 120 20 L 120 120 L 20 120 Z"); offset-distance: 125%; }
            #wrap_neg { offset-path: path("M 20 20 L 120 20 L 120 120 L 20 120 Z"); offset-distance: -25%; }
            #cubic { offset-path: path("M 20 160 C 20 60, 180 60, 180 160"); offset-distance: 50%; }
        </style></head><body>
            <div id="stage">
                <div id="wrap_pos" class="box"></div>
                <div id="wrap_neg" class="box"></div>
                <div id="cubic" class="box"></div>
            </div>
            <div id="out"></div>
            <script>
                const c = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return Math.round(b.left + b.width / 2) + "," + Math.round(b.top + b.height / 2);
                };
                document.getElementById("out").textContent = [c("wrap_pos"), c("wrap_neg"), c("cubic")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // 125% wraps to 25% = (120,20), -25% wraps to 75% = (20,120), symmetric cubic midpoint at x=100, y=85
        assert_eq!(text_of(&mut host, "out"), "120,20|20,120|100,85");
    }

    #[test]
    fn offset_path_ray_angles_and_all_five_ray_sizes() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #stage { position: relative; width: 200px; height: 100px; }
            .b { position: absolute; left: 0; top: 0; width: 20px; height: 20px; offset-distance: 100%; offset-rotate: 0deg; }
            #cs { offset-path: ray(0deg closest-side); }
            #fs { offset-path: ray(90deg farthest-side); }
            #sides { offset-path: ray(90deg sides); }
            #cc { offset-path: ray(90deg closest-corner at 40px 30px); }
            #fc { offset-path: ray(180deg farthest-corner at 40px 30px); }
        </style></head><body>
            <div id="stage">
                <div id="cs" class="b"></div>
                <div id="fs" class="b"></div>
                <div id="sides" class="b"></div>
                <div id="cc" class="b"></div>
                <div id="fc" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const c = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return Math.round(b.left + b.width / 2) + "," + Math.round(b.top + b.height / 2);
                };
                document.getElementById("out").textContent = [c("cs"), c("fs"), c("sides"), c("cc"), c("fc")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // stage 200x100 with default center (100,50)
        // cs 0deg up by 50 -> (100,0); fs 90deg right by 100 -> (200,50); sides 90deg right by 100 -> (200,50)
        // at (40,30): closest corner (0,0) dist=50 -> (90,30); farthest corner (200,100) dist=hypot(160,70)=175 -> (40,205)
        assert_eq!(
            text_of(&mut host, "out"),
            "100,0|200,50|200,50|90,30|40,205"
        );
    }

    #[test]
    fn offset_path_ray_contain_and_at_position() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #stage { position: relative; width: 200px; height: 100px; }
            .b { position: absolute; left: 0; top: 0; width: 40px; height: 20px; offset-distance: 100%; offset-rotate: 0deg; }
            #contained { offset-path: ray(90deg closest-side contain); }
            #positioned { offset-path: ray(90deg sides at 30px 40px); }
        </style></head><body>
            <div id="stage">
                <div id="contained" class="b"></div>
                <div id="positioned" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const c = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return Math.round(b.left + b.width / 2) + "," + Math.round(b.top + b.height / 2);
                };
                document.getElementById("out").textContent = c("contained") + "|" + c("positioned");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // closest-side=50 reduced by 0.5*max(40,20)=20 -> 30 right of (100,50) = (130,50); sides from (30,40) east -> (200,40)
        assert_eq!(text_of(&mut host, "out"), "130,50|200,40");
    }

    #[test]
    fn offset_path_basic_shapes_circle_and_ellipse_clockwise_from_three_oclock() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #stage { position: relative; width: 240px; height: 200px; }
            .b { position: absolute; left: 0; top: 0; width: 20px; height: 20px; offset-rotate: 0deg; }
            #c0 { offset-path: circle(40px at 100px 100px); offset-distance: 0%; }
            #c25 { offset-path: circle(40px at 100px 100px); offset-distance: 25%; }
            #c50 { offset-path: circle(40px at 100px 100px); offset-distance: 50%; }
            #c75 { offset-path: circle(40px at 100px 100px); offset-distance: 75%; }
            #e50 { offset-path: ellipse(60px 30px at 100px 100px); offset-distance: 50%; }
        </style></head><body>
            <div id="stage">
                <div id="c0" class="b"></div>
                <div id="c25" class="b"></div>
                <div id="c50" class="b"></div>
                <div id="c75" class="b"></div>
                <div id="e50" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const c = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return Math.round(b.left + b.width / 2) + "," + Math.round(b.top + b.height / 2);
                };
                document.getElementById("out").textContent = [c("c0"), c("c25"), c("c50"), c("c75"), c("e50")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "140,100|100,140|60,100|100,60|40,100"
        );
    }

    #[test]
    fn offset_path_basic_shapes_inset_rect_xywh_polygon_and_coord_box() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #stage {
                position: relative;
                margin: 10px;
                border: 10px solid transparent;
                padding: 10px;
                width: 240px;
                height: 140px;
            }
            .b { position: absolute; left: 0; top: 0; width: 10px; height: 10px; offset-rotate: 0deg; }
            #in0 { offset-path: inset(10px 20px 10px 20px) padding-box; offset-distance: 0%; }
            #r0 { offset-path: rect(15px 150px 85px 25px) padding-box; offset-distance: 0%; }
            #x0 { offset-path: xywh(30px 20px 80px 40px) padding-box; offset-distance: 0%; }
            #p50 { offset-path: polygon(0px 0px, 100px 0px, 100px 100px, 0px 100px) content-box; offset-distance: 50%; }
            #cb0 { offset-path: border-box; offset-distance: 0%; }
            #cc0 { offset-path: content-box; offset-distance: 0%; }
        </style></head><body>
            <div id="stage">
                <div id="in0" class="b"></div>
                <div id="r0" class="b"></div>
                <div id="x0" class="b"></div>
                <div id="p50" class="b"></div>
                <div id="cb0" class="b"></div>
                <div id="cc0" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const c = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return Math.round(b.left + b.width / 2) + "," + Math.round(b.top + b.height / 2);
                };
                document.getElementById("out").textContent = [c("in0"), c("r0"), c("x0"), c("p50"), c("cb0"), c("cc0")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // stage border-box starts at (10,10), padding-box at (20,20), content-box at (30,30)
        assert_eq!(
            text_of(&mut host, "out"),
            "40,30|45,35|50,40|130,130|10,10|30,30"
        );
    }

    #[test]
    fn offset_rotate_auto_reverse_additive_angle_and_fixed_angle() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #stage { position: relative; width: 300px; height: 200px; }
            .bar {
                position: absolute; left: 0; top: 0; width: 40px; height: 10px;
                offset-path: path("M 50 50 L 50 150");
                offset-distance: 50%;
            }
            #auto { offset-rotate: auto; background: #ff0000; }
            #rev { offset-rotate: reverse; }
            #add1 { offset-rotate: auto -90deg; }
            #add2 { offset-rotate: -90deg auto; }
            #fix { offset-rotate: 0deg; }
        </style></head><body>
            <div id="stage">
                <div id="auto" class="bar"></div>
                <div id="rev" class="bar"></div>
                <div id="add1" class="bar"></div>
                <div id="add2" class="bar"></div>
                <div id="fix" class="bar"></div>
            </div>
            <div id="out"></div>
            <script>
                const sz = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return Math.round(b.width) + "x" + Math.round(b.height);
                };
                document.getElementById("out").textContent = [sz("auto"), sz("rev"), sz("add1"), sz("add2"), sz("fix")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // vertical downward path has tangent 90deg: auto/reverse -> 10x40; auto -90deg / -90deg auto / 0deg -> 40x10
        assert_eq!(text_of(&mut host, "out"), "10x40|10x40|40x10|40x10|40x10");
        assert_eq!(&pixel_at(&canvas, 50, 85)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 65, 100)[..3], &[255, 255, 255]);
    }

    #[test]
    fn offset_anchor_auto_vs_explicit_position_and_transform_origin() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #stage { position: relative; width: 240px; height: 180px; }
            .b {
                position: absolute; left: 0; top: 0; width: 40px; height: 20px;
                offset-path: path("M 100 80 L 200 80");
                offset-distance: 0%;
                offset-rotate: 0deg;
            }
            #def { offset-anchor: auto; }
            #org { transform-origin: 0% 0%; offset-anchor: auto; }
            #tl { offset-anchor: 0% 0%; }
            #br { offset-anchor: 100% 100%; }
        </style></head><body>
            <div id="stage">
                <div id="def" class="b"></div>
                <div id="org" class="b"></div>
                <div id="tl" class="b"></div>
                <div id="br" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const p = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return Math.round(b.left) + "," + Math.round(b.top);
                };
                document.getElementById("out").textContent = [p("def"), p("org"), p("tl"), p("br")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // anchor aligns to (100,80): center(20,10)->(80,70), origin(0,0)->(100,80), tl(0,0)->(100,80), br(40,20)->(60,60)
        assert_eq!(text_of(&mut host, "out"), "80,70|100,80|100,80|60,60");
    }

    #[test]
    fn offset_position_normal_auto_and_explicit_with_none_and_ray() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #stage { position: relative; width: 200px; height: 100px; }
            .b { position: absolute; left: 10px; top: 10px; width: 40px; height: 20px; }
            #norm { offset-path: none; offset-position: normal; }
            #pos_only { offset-path: none; offset-position: 100% 50%; }
            #ray_pos { offset-path: ray(90deg sides); offset-position: 20px 30px; offset-distance: 50%; offset-rotate: 0deg; }
            #circ_pos { offset-path: circle(20px); offset-position: 80px 60px; offset-distance: 0%; offset-rotate: 0deg; }
        </style></head><body>
            <div id="stage">
                <div id="norm" class="b"></div>
                <div id="pos_only" class="b"></div>
                <div id="ray_pos" class="b"></div>
                <div id="circ_pos" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const p = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return Math.round(b.left) + "," + Math.round(b.top);
                };
                document.getElementById("out").textContent = [p("norm"), p("pos_only"), p("ray_pos"), p("circ_pos")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // norm: stays at (10,10); pos_only: right-center(40,10) at (200,50)->(160,40)
        // ray_pos: 50% of 180px from (20,30) = center (110,30)->(90,20); circ_pos: 3 o'clock (100,60)->(80,50)
        assert_eq!(text_of(&mut host, "out"), "10,10|160,40|90,20|80,50");
    }

    #[test]
    fn offset_shorthand_parsing_resets_longhands_and_overrides() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #stage { position: relative; width: 240px; height: 160px; }
            .b { position: absolute; left: 0; top: 0; width: 20px; height: 10px; }
            #reset {
                offset-distance: 80%;
                offset-rotate: 90deg;
                offset-anchor: 0% 0%;
                offset: path("M 40 40 L 140 40");
            }
            #full {
                offset: path("M 20 80 L 120 80") 50% 0deg / 0% 0%;
                offset-distance: 100%;
            }
        </style></head><body>
            <div id="stage">
                <div id="reset" class="b"></div>
                <div id="full" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return [b.left, b.top, b.width, b.height].map(Math.round).join(",");
                };
                document.getElementById("out").textContent = r("reset") + "|" + r("full");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // reset: shorthand resets distance=0%, rotate=auto (0deg), anchor=auto (10,5) -> left=30, top=35
        // full: longhand distance=100% overrides 50%, anchor=0,0 at (120,80) -> left=120, top=80
        assert_eq!(text_of(&mut host, "out"), "30,35,20,10|120,80,20,10");
    }

    #[test]
    fn offset_distance_rotate_and_path_smooth_transitions() {
        let mut host = open_host(
            r#"<!doctype html><html><head><style>
                * { margin: 0; padding: 0; box-sizing: border-box; }
                body { background: #ffffff; }
                #stage { position: relative; width: 240px; height: 200px; }
                #box {
                    position: absolute; left: 0; top: 0; width: 20px; height: 20px;
                    background: #00aa00;
                    offset-path: path("M 20 40 L 220 40");
                    offset-distance: 0%;
                    offset-rotate: 0deg;
                    transition: offset-distance 200ms linear;
                }
                #box.go { offset-distance: 100%; }
                #ray {
                    position: absolute; left: 0; top: 0; width: 20px; height: 20px;
                    offset-path: ray(0deg closest-side at 100px 100px);
                    offset-distance: 60px;
                    offset-rotate: 0deg;
                    transition: offset-path 200ms linear;
                }
                #ray.go { offset-path: ray(90deg closest-side at 100px 100px); }
            </style></head><body>
                <div id="stage"><div id="box"></div><div id="ray"></div></div>
                <button id="snap">s</button><div id="bpos"></div><div id="rpos"></div>
                <script>
                    document.getElementById("snap").addEventListener("click", () => {
                        const c = id => {
                            const b = document.getElementById(id).getBoundingClientRect();
                            return (b.left + b.width / 2).toFixed(1) + "," + (b.top + b.height / 2).toFixed(1);
                        };
                        document.getElementById("bpos").textContent = c("box");
                        document.getElementById("rpos").textContent = c("ray");
                    });
                </script>
            </body></html>"#,
            VIEWPORT,
        );
        snap(&mut host);
        let (bx0, _) = center_of(&mut host, "bpos");
        assert!((bx0 - 20.0).abs() < 1.0, "start bx={bx0}");

        set_attr(&mut host, "box", "class", "go");
        set_attr(&mut host, "ray", "class", "go");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);
        let (bx1, by1) = center_of(&mut host, "bpos");
        let (rx1, ry1) = center_of(&mut host, "rpos");
        assert!(
            bx1 > 100.0 && bx1 < 140.0 && (by1 - 40.0).abs() < 1.0,
            "mid box=({bx1},{by1})"
        );
        // ray at 45deg, dist 60 from (100,100) -> ~(142.4, 57.6)
        assert!(
            rx1 > 130.0 && rx1 < 155.0 && ry1 > 45.0 && ry1 < 70.0,
            "mid ray=({rx1},{ry1})"
        );
        let canvas = render_frame(&mut host);
        assert_eq!(
            &pixel_at(&canvas, bx1.round() as u32, 40)[..3],
            &[0, 170, 0]
        );
    }

    #[test]
    fn offset_distance_scroll_driven_animation_updates_on_scroll() {
        let html = r#"<!doctype html><html><head><style>
            @keyframes ride { from { offset-distance: 0%; } to { offset-distance: 100%; } }
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { height: 700px; background: #ffffff; }
            #rider {
                position: fixed; left: 0; top: 0; width: 20px; height: 20px;
                background: #0000ff;
                offset-path: path("M 20 50 L 220 50");
                offset-rotate: 0deg;
                animation: ride linear both;
                animation-timeline: scroll(root);
            }
        </style></head><body>
            <div id="rider"></div>
            <div id="out"></div>
            <script>
                const cx = () => {
                    const b = document.getElementById("rider").getBoundingClientRect();
                    return Math.round(b.left + b.width / 2);
                };
                const x0 = cx();
                window.scrollTo(0, 200);
                const x1 = cx();
                window.scrollTo(0, 400);
                const x2 = cx();
                window.scrollTo(0, 200);
                document.getElementById("out").textContent = [x0, x1, x2].join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "20,120,220");
        assert_eq!(&pixel_at(&canvas, 120, 50)[..3], &[0, 0, 255]);
    }

    #[test]
    fn individual_transforms_compose_translate_rotate_scale_before_transform() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #stage { position: relative; width: 320px; height: 240px; }
            .b { position: absolute; left: 100px; top: 100px; width: 20px; height: 20px; }
            #rot_then_tr { rotate: 90deg; transform: translate(40px, 0px); background: #ff0000; }
            #scale_then_tr { scale: 2; transform: translate(20px, 0px); }
            #full_chain {
                translate: 30px 0px;
                rotate: 90deg;
                scale: 2;
                transform: translate(10px, 0px);
            }
        </style></head><body>
            <div id="stage">
                <div id="rot_then_tr" class="b"></div>
                <div id="scale_then_tr" class="b"></div>
                <div id="full_chain" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const c = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return [b.left + b.width / 2, b.top + b.height / 2, b.width].map(Math.round).join(",");
                };
                document.getElementById("out").textContent = [c("rot_then_tr"), c("scale_then_tr"), c("full_chain")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // base center (110,110)
        // rot_then_tr: rotate(90deg) * translate(40,0) shifts center by (0,+40) -> (110,150)
        // scale_then_tr: scale(2) * translate(20,0) shifts center by (+40,0) -> (150,110), width 40
        // full_chain: translate(30,0) * rotate(90deg) * scale(2) * translate(10,0) -> (140,130), width 40
        assert_eq!(
            text_of(&mut host, "out"),
            "110,150,20|150,110,40|140,130,40"
        );
        assert_eq!(&pixel_at(&canvas, 110, 150)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 150, 110)[..3], &[255, 255, 255]);
    }

    #[test]
    fn individual_transforms_respect_transform_origin_percent_scale_and_z_lengths() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            #stage { position: relative; width: 300px; height: 200px; }
            .b { position: absolute; left: 50px; top: 50px; width: 40px; height: 20px; }
            #orig0 { transform-origin: 0 0; scale: 150% 50%; }
            #orig50 { transform-origin: 50% 50%; scale: 150% 50%; }
            #tz { translate: 10px 20px 30px; }
            #bad_tz { translate: 10px 20px 50%; }
        </style></head><body>
            <div id="stage">
                <div id="orig0" class="b"></div>
                <div id="orig50" class="b"></div>
                <div id="tz" class="b"></div>
                <div id="bad_tz" class="b"></div>
            </div>
            <div id="out"></div>
            <script>
                const r = id => {
                    const b = document.getElementById(id).getBoundingClientRect();
                    return [b.left, b.top, b.width, b.height].map(Math.round).join(",");
                };
                document.getElementById("out").textContent = [r("orig0"), r("orig50"), r("tz"), r("bad_tz")].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // orig0 stays anchored at (50,50) size 60x10; orig50 centers at (70,60)->(40,55,60,10)
        // tz shifts to (60,70); bad_tz rejects percentage on z leaving box at (50,50)
        assert_eq!(
            text_of(&mut host, "out"),
            "50,50,60,10|40,55,60,10|60,70,40,20|50,50,40,20"
        );
    }

    #[test]
    fn individual_rotate_axis_ordering_and_3d_slerp_transition() {
        let mut host = open_host(
            r#"<!doctype html><html><head><style>
                * { margin: 0; padding: 0; box-sizing: border-box; }
                #stage { position: relative; width: 300px; height: 200px; }
                .b { position: absolute; left: 50px; top: 50px; width: 40px; height: 10px; }
                #a { rotate: z 90deg; }
                #b { rotate: 90deg z; }
                #c { rotate: 0 0 1 90deg; }
                #slerp {
                    position: absolute; left: 140px; top: 50px; width: 40px; height: 40px;
                    rotate: x 0deg;
                    transition: rotate 200ms linear;
                }
                #slerp.go { rotate: y 90deg; }
            </style></head><body>
                <div id="stage">
                    <div id="a" class="b"></div>
                    <div id="b" class="b"></div>
                    <div id="c" class="b"></div>
                    <div id="slerp"></div>
                </div>
                <button id="snap">s</button><div id="out"></div><div id="sw"></div>
                <script>
                    const sz = id => {
                        const b = document.getElementById(id).getBoundingClientRect();
                        return Math.round(b.width) + "x" + Math.round(b.height);
                    };
                    document.getElementById("out").textContent = [sz("a"), sz("b"), sz("c")].join("|");
                    document.getElementById("snap").addEventListener("click", () => {
                        document.getElementById("sw").textContent = String(
                            document.getElementById("slerp").getBoundingClientRect().width
                        );
                    });
                </script>
            </body></html>"#,
            VIEWPORT,
        );
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "10x40|10x40|10x40");

        set_attr(&mut host, "slerp", "class", "go");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);
        // 45deg around y shrinks width 40*cos(45deg) ~= 28.3
        let w = parse_f32_text(&mut host, "sw");
        assert!(w > 22.0 && w < 34.0, "3d rotate midpoint width={w}");
    }

    #[test]
    fn individual_translate_and_scale_smooth_transitions_from_none() {
        let mut host = open_host(
            r#"<!doctype html><html><head><style>
                * { margin: 0; padding: 0; box-sizing: border-box; }
                #box {
                    position: absolute; left: 20px; top: 20px; width: 20px; height: 20px;
                    transform-origin: 0 0;
                    translate: none;
                    scale: none;
                    transition: translate 200ms linear, scale 200ms linear;
                }
                #box.go { translate: 80px 40px; scale: 3 2; }
            </style></head><body>
                <div id="box"></div><button id="snap">s</button><div id="out"></div>
                <script>
                    document.getElementById("snap").addEventListener("click", () => {
                        const b = document.getElementById("box").getBoundingClientRect();
                        document.getElementById("out").textContent = [b.left, b.top, b.width, b.height].map(Math.round).join(",");
                    });
                </script>
            </body></html>"#,
            VIEWPORT,
        );
        snap(&mut host);
        assert_eq!(text_of(&mut host, "out"), "20,20,20,20");
        set_attr(&mut host, "box", "class", "go");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);
        // halfway: translate=(40,20) -> left=60,top=40; scale=(2,1.5) -> size 40x30
        assert_eq!(text_of(&mut host, "out"), "60,40,40,30");
    }

    #[test]
    fn individual_transforms_and_motion_path_establish_containing_block() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            .wrap { margin: 30px 0 0 40px; width: 120px; height: 40px; }
            #w_tr { translate: 0px 0px; }
            #w_rot { rotate: 0deg; }
            #w_sc { scale: 1; }
            #w_mp { offset-path: path("M 100 20 L 200 20"); offset-distance: 0%; offset-rotate: 0deg; }
            .abs { position: absolute; left: 5px; top: 5px; width: 10px; height: 10px; }
        </style></head><body>
            <div id="w_tr" class="wrap"><div id="a1" class="abs"></div></div>
            <div id="w_rot" class="wrap"><div id="a2" class="abs"></div></div>
            <div id="w_sc" class="wrap"><div id="a3" class="abs"></div></div>
            <div id="w_mp" class="wrap"><div id="a4" class="abs"></div></div>
            <div id="out"></div>
            <script>
                const rel = (p, c) => {
                    const pr = document.getElementById(p).getBoundingClientRect();
                    const cr = document.getElementById(c).getBoundingClientRect();
                    return Math.round(cr.left - pr.left) + "," + Math.round(cr.top - pr.top);
                };
                document.getElementById("out").textContent = [
                    rel("w_tr", "a1"), rel("w_rot", "a2"), rel("w_sc", "a3"), rel("w_mp", "a4")
                ].join("|");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "5,5|5,5|5,5|5,5");
    }

    #[test]
    fn svg_elements_apply_css_individual_transforms() {
        let html = r##"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #r {
                translate: 60px 20px;
                scale: 2;
                transform-origin: 0 0;
            }
        </style></head><body>
            <svg width="200" height="120" viewBox="0 0 200 120">
                <rect id="r" x="0" y="0" width="20" height="20" fill="#ff0000"/>
            </svg>
        </body></html>"##;

        let mut host = open_host(html, VIEWPORT);
        let canvas = render_frame(&mut host);
        // rect 0..20 scaled 2x -> 0..40, translated by (60,20) -> 60..100 x 20..60
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 80, 40)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 110, 40)[..3], &[255, 255, 255]);
    }

    #[test]
    fn css_supports_individual_transforms_and_motion_path_validation() {
        let html = r#"<!doctype html><html><body>
            <div id="out"></div>
            <script>
                const checks = [
                    CSS.supports("translate", "10px 20px 30px"),
                    CSS.supports("translate", "10px 20px 5%"),
                    CSS.supports("translate", "auto"),
                    CSS.supports("rotate", "45deg"),
                    CSS.supports("rotate", "x 45deg"),
                    CSS.supports("rotate", "45deg y"),
                    CSS.supports("rotate", "1 0 0 45deg"),
                    CSS.supports("rotate", "x y 45deg"),
                    CSS.supports("scale", "150% 2"),
                    CSS.supports("offset-path", 'path("M 0 0 L 10 10")'),
                    CSS.supports("offset-path", "ray(45deg closest-side contain)"),
                    CSS.supports("offset-path", "ray(45deg invalid)"),
                    CSS.supports("offset-distance", "50%"),
                    CSS.supports("offset-rotate", "auto 30deg"),
                    CSS.supports("offset-rotate", "auto reverse"),
                    CSS.supports("offset-anchor", "50% 0%"),
                    CSS.supports("offset-position", "right 10px bottom 5px"),
                    CSS.supports("offset", 'path("M 0 0 L 50 0") 50% auto / 0% 0%'),
                    CSS.supports("offset", "50%"),
                    CSS.supports("offset", "auto 45deg")
                ];
                document.getElementById("out").textContent = checks.join(",");
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(
            text_of(&mut host, "out"),
            "true,false,false,true,true,true,true,false,true,true,true,false,true,true,false,true,true,true,true,false"
        );
    }

    #[test]
    fn offset_shorthand_transition_composes_with_individual_translate_and_transform() {
        let mut host = open_host(
            r#"<!doctype html><html><head><style>
                * { margin: 0; padding: 0; box-sizing: border-box; }
                body { background: #ffffff; }
                #stage { position: relative; width: 300px; height: 200px; }
                #mover {
                    position: absolute; left: 0; top: 0; width: 20px; height: 20px;
                    background: #cc00cc;
                    translate: 20px 0px;
                    offset: path("M 20 60 L 120 60") 0% 0deg;
                    transform: translate(10px, 0px);
                    transition: offset-distance 200ms linear;
                }
                #mover.go { offset-distance: 100%; }
            </style></head><body>
                <div id="stage"><div id="mover"></div></div>
                <button id="snap">s</button><div id="pos"></div>
                <script>
                    document.getElementById("snap").addEventListener("click", () => {
                        const b = document.getElementById("mover").getBoundingClientRect();
                        document.getElementById("pos").textContent =
                            (b.left + b.width / 2).toFixed(1) + "," + (b.top + b.height / 2).toFixed(1);
                    });
                </script>
            </body></html>"#,
            VIEWPORT,
        );
        snap(&mut host);
        // start: translate(20) + path(20) + transform(10) = 50
        let (x0, y0) = center_of(&mut host, "pos");
        assert!(
            (x0 - 50.0).abs() < 1.0 && (y0 - 60.0).abs() < 1.0,
            "start=({x0},{y0})"
        );
        set_attr(&mut host, "mover", "class", "go");
        host.input(InputEvent::AdvanceTime(1)).unwrap();
        host.input(InputEvent::AdvanceTime(100)).unwrap();
        snap(&mut host);
        // mid: translate(20) + path(70) + transform(10) = 100
        let (x1, y1) = center_of(&mut host, "pos");
        assert!(
            x1 > 90.0 && x1 < 110.0 && (y1 - 60.0).abs() < 1.0,
            "mid=({x1},{y1})"
        );
        let canvas = render_frame(&mut host);
        assert_eq!(
            &pixel_at(&canvas, x1.round() as u32, 60)[..3],
            &[204, 0, 204]
        );
    }
}

mod css_fragmentation_polish {
    use super::*;

    fn page_line_count(page: &LayoutDocument) -> usize {
        let mut ys = Vec::new();
        let mut stack = vec![&page.root];
        while let Some(b) = stack.pop() {
            for run in &b.text {
                let y = run.y.round() as i32;
                if !ys.iter().any(|&prev: &i32| (prev - y).abs() <= 2) {
                    ys.push(y);
                }
            }
            for child in &b.children {
                stack.push(child);
            }
        }
        ys.len()
    }

    fn page_has_node(page: &LayoutDocument, target: ceri_engine::NodeId) -> bool {
        let mut stack = vec![&page.root];
        while let Some(b) = stack.pop() {
            if b.node == target {
                return true;
            }
            for child in &b.children {
                stack.push(child);
            }
        }
        false
    }

    fn page_box_rect(
        page: &LayoutDocument,
        target: ceri_engine::NodeId,
    ) -> Option<ceri_engine::Rect> {
        let mut stack = vec![&page.root];
        while let Some(b) = stack.pop() {
            if b.node == target {
                return Some(b.rect);
            }
            for child in &b.children {
                stack.push(child);
            }
        }
        None
    }

    #[test]
    fn orphans_and_widows_enforce_minimum_lines_in_multicol() {
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            .mc {
                width: 220px; column-count: 2; column-gap: 20px;
                font-size: 16px; line-height: 20px;
            }
            #mc_keep p { orphans: 4; widows: 4; }
            #mc_widow { height: 80px; column-fill: auto; }
            #mc_widow p { orphans: 2; widows: 2; }
            #mc_direct { height: 80px; column-fill: auto; orphans: 2; widows: 2; }
        </style></head><body>
            <div id="mc_keep" class="mc">
                <p id="p_keep">one<br>two<br>three<br>four<br>five</p>
            </div>
            <div id="mc_widow" class="mc">
                <p id="p_widow">one<br>two<br>three<br>four<br>five</p>
            </div>
            <div id="mc_direct" class="mc">one<br>two<br>three<br>four<br>five</div>
            <div id="out"></div>
            <script>
                const keep = document.getElementById("p_keep").getClientRects();
                const wid = document.getElementById("p_widow").getClientRects();
                const hs = Array.from(wid).map(r => Math.round(r.height)).join(",");
                document.getElementById("out").textContent = keep.length + "|" + wid.length + ":" + hs;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        // p_keep: 5 lines with orphans=4, widows=4 (4+4>5) stays whole in col 0 (1 rect)
        // p_widow: 5 lines in 80px col would split 4+1, widows=2 pulls line 4 so col 0 has 3 lines (60px) and col 1 has 2 lines (40px)
        assert_eq!(text_of(&mut host, "out"), "1|2:60,40");
    }

    #[test]
    fn orphans_and_widows_enforce_minimum_lines_in_paged_media() {
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div class="section">
                    <p id="p1">l1<br>l2<br>l3<br>l4<br>l5</p>
                </div>
            </body></html>"#,
        )
        .expect("doc");
        // content area height = 80px (4 lines at 20px), inherited widows=2 must pull line 4 to page 2 -> 3 + 2
        let sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 200px 100px; margin: 10px; }
            .section { font-size: 16px; line-height: 20px; orphans: 2; widows: 2; }
            "#,
        )
        .expect("sheet");
        let pages = LayoutDocument::paginate(
            &doc,
            &sheet,
            Size {
                width: 200.0,
                height: 100.0,
            },
        );
        assert_eq!(pages.len(), 2);
        assert_eq!(page_line_count(&pages[0]), 3);
        assert_eq!(page_line_count(&pages[1]), 2);

        // when lead block leaves room for only 1 line (< orphans=2), whole paragraph moves to page 2
        let doc2 = Document::parse(
            r#"<!doctype html><html><body>
                <div id="lead"></div>
                <p id="p2">a<br>b<br>c<br>d</p>
            </body></html>"#,
        )
        .expect("doc2");
        let sheet2 = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 200px 100px; margin: 10px; }
            #lead { height: 55px; }
            #p2 { font-size: 16px; line-height: 20px; orphans: 2; widows: 2; }
            "#,
        )
        .expect("sheet2");
        let pages2 = LayoutDocument::paginate(
            &doc2,
            &sheet2,
            Size {
                width: 200.0,
                height: 100.0,
            },
        );
        assert_eq!(pages2.len(), 2);
        assert_eq!(page_line_count(&pages2[0]), 0);
        assert_eq!(page_line_count(&pages2[1]), 4);
    }

    #[test]
    fn chained_break_after_and_break_before_avoid_with_orphans() {
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div id="lead"></div>
                <h2 id="h2">Heading</h2>
                <h3 id="h3">Sub</h3>
                <p id="body">a<br>b<br>c<br>d</p>
            </body></html>"#,
        )
        .expect("doc");
        // page content height = 120px; lead=55px leaves 65px. h2(20)+h3(20)+2 orphan lines(40)=80 > 65 -> whole chain moves together
        let sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 220px 140px; margin: 10px; }
            #lead { height: 55px; }
            #h2 { height: 20px; break-after: avoid; }
            #h3 { height: 20px; break-after: avoid; }
            #body { font-size: 16px; line-height: 20px; orphans: 2; widows: 2; }
            "#,
        )
        .expect("sheet");
        let pages = LayoutDocument::paginate(
            &doc,
            &sheet,
            Size {
                width: 220.0,
                height: 140.0,
            },
        );
        let h2 = doc.find_element_by_id("h2").unwrap();
        let h3 = doc.find_element_by_id("h3").unwrap();
        let body = doc.find_element_by_id("body").unwrap();
        assert_eq!(pages.len(), 2);
        assert!(!page_has_node(&pages[0], h2) && !page_has_node(&pages[0], h3));
        assert!(
            page_has_node(&pages[1], h2)
                && page_has_node(&pages[1], h3)
                && page_has_node(&pages[1], body)
        );
    }

    #[test]
    fn break_inside_avoid_page_vs_avoid_column_scoping() {
        // avoid-page allows splitting across columns, while avoid-column keeps whole in multicol
        let html = r#"<!doctype html><html><head><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            .mc { width: 220px; height: 60px; column-count: 2; column-gap: 20px; column-fill: auto; font-size: 16px; line-height: 20px; }
            .lead { height: 20px; }
            #ap { break-inside: avoid-page; orphans: 1; widows: 1; }
            #ac { break-inside: avoid-column; orphans: 1; widows: 1; }
        </style></head><body>
            <div class="mc"><div class="lead"></div><p id="ap">a<br>b<br>c</p></div>
            <div class="mc"><div class="lead"></div><p id="ac">a<br>b<br>c</p></div>
            <div id="out"></div>
            <script>
                document.getElementById("out").textContent =
                    document.getElementById("ap").getClientRects().length + "," +
                    document.getElementById("ac").getClientRects().length;
            </script>
        </body></html>"#;

        let mut host = open_host(html, VIEWPORT);
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "2,1");

        // in paged media, avoid-column still splits across pages while avoid-page stays whole
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div class="lead"></div>
                <p id="ac">a<br>b<br>c</p>
            </body></html>"#,
        )
        .expect("doc");
        let sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 200px 80px; margin: 10px; }
            .lead { height: 20px; }
            #ac { font-size: 16px; line-height: 20px; break-inside: avoid-column; orphans: 1; widows: 1; }
            "#,
        )
        .expect("sheet");
        let pages = LayoutDocument::paginate(
            &doc,
            &sheet,
            Size {
                width: 200.0,
                height: 80.0,
            },
        );
        assert_eq!(pages.len(), 2);
        assert_eq!(page_line_count(&pages[0]), 2);
        assert_eq!(page_line_count(&pages[1]), 1);
    }

    #[test]
    fn flex_row_stays_side_by_side_and_flex_wrap_fragments_by_row() {
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div id="row">
                    <div id="r1" class="cell"></div>
                    <div id="r2" class="cell"></div>
                </div>
                <div id="wrap">
                    <div id="w1" class="wcell"></div>
                    <div id="w2" class="wcell"></div>
                    <div id="w3" class="wcell"></div>
                    <div id="w4" class="wcell"></div>
                </div>
            </body></html>"#,
        )
        .expect("doc");
        let sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 220px 110px; margin: 10px; }
            #row { display: flex; width: 200px; }
            .cell { width: 100px; height: 30px; }
            #wrap { display: flex; flex-wrap: wrap; width: 200px; row-gap: 10px; }
            .wcell { width: 100px; height: 40px; }
            "#,
        )
        .expect("sheet");
        // content area height = 90px: #row(30) + wrap row 1(40) = 70 fits on page 0; wrap row 2(40) splits to page 1
        let pages = LayoutDocument::paginate(
            &doc,
            &sheet,
            Size {
                width: 220.0,
                height: 110.0,
            },
        );
        assert_eq!(pages.len(), 2);
        let r1 = page_box_rect(&pages[0], doc.find_element_by_id("r1").unwrap()).unwrap();
        let r2 = page_box_rect(&pages[0], doc.find_element_by_id("r2").unwrap()).unwrap();
        assert!(
            (r1.y - r2.y).abs() < 0.5 && (r2.x - r1.x - 100.0).abs() < 0.5,
            "r1={r1:?} r2={r2:?}"
        );
        let w1 = page_box_rect(&pages[0], doc.find_element_by_id("w1").unwrap()).unwrap();
        let w2 = page_box_rect(&pages[0], doc.find_element_by_id("w2").unwrap()).unwrap();
        assert!((w1.y - w2.y).abs() < 0.5 && (w2.x - w1.x - 100.0).abs() < 0.5);
        let w3 = page_box_rect(&pages[1], doc.find_element_by_id("w3").unwrap()).unwrap();
        let w4 = page_box_rect(&pages[1], doc.find_element_by_id("w4").unwrap()).unwrap();
        assert!((w3.y - w4.y).abs() < 0.5 && (w4.x - w3.x - 100.0).abs() < 0.5);
    }

    #[test]
    fn grid_multi_row_fragmentation_preserves_columns_and_row_spans() {
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div id="grid">
                    <div id="span" class="item"></div>
                    <div id="a" class="item"></div>
                    <div id="b" class="item"></div>
                    <div id="c" class="item"></div>
                    <div id="d" class="item"></div>
                </div>
            </body></html>"#,
        )
        .expect("doc");
        // 2-col grid: #span covers rows 1..3 (70px total), #c+#d sit in row 3 (35px)
        // content area height = 90px: rows 1-2 stay atomically on page 0 (70px), row 3 breaks to page 1 preserving 2 columns
        let sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 220px 110px; margin: 10px; }
            #grid {
                display: grid; width: 200px;
                grid-template-columns: 100px 100px;
                grid-template-rows: 30px 30px 35px;
                row-gap: 10px;
            }
            #span { grid-column: 1; grid-row: 1 / 3; }
            #a { grid-column: 2; grid-row: 1; }
            #b { grid-column: 2; grid-row: 2; }
            #c { grid-column: 1; grid-row: 3; }
            #d { grid-column: 2; grid-row: 3; }
            "#,
        )
        .expect("sheet");
        let pages = LayoutDocument::paginate(
            &doc,
            &sheet,
            Size {
                width: 220.0,
                height: 110.0,
            },
        );
        assert_eq!(pages.len(), 2);
        let id = |s| doc.find_element_by_id(s).unwrap();
        assert!(
            page_has_node(&pages[0], id("span"))
                && page_has_node(&pages[0], id("a"))
                && page_has_node(&pages[0], id("b"))
        );
        assert!(!page_has_node(&pages[0], id("c")));
        let c = page_box_rect(&pages[1], id("c")).unwrap();
        let d = page_box_rect(&pages[1], id("d")).unwrap();
        assert!(
            (c.y - d.y).abs() < 0.5 && (d.x - c.x - 100.0).abs() < 0.5,
            "c={c:?} d={d:?}"
        );
    }

    #[test]
    fn decorated_container_slicing_strips_internal_borders_across_pages() {
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div id="card">
                    <div class="row" style="background:#00cc00"></div>
                    <div class="row" style="background:#0000cc"></div>
                </div>
            </body></html>"#,
        )
        .expect("doc");
        // content area height = 70px: top border(6)+row1(50)=56 fits on page 0; row2(50)+bottom border(6)=56 moves to page 1
        let sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 200px 90px; margin: 10px; background: #ffffff; }
            #card { border: 6px solid #ff0000; background: #ffffff; }
            .row { height: 50px; }
            "#,
        )
        .expect("sheet");
        let pages = LayoutDocument::paginate(
            &doc,
            &sheet,
            Size {
                width: 200.0,
                height: 90.0,
            },
        );
        assert_eq!(pages.len(), 2);
        let c0 = pages[0].paint();
        let c1 = pages[1].paint();
        // page 0 keeps top red border at y=12, strips bottom red border right below row 1 (y=68 is white)
        assert_eq!(&pixel_at(&c0, 100, 12)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&c0, 100, 35)[..3], &[0, 204, 0]);
        assert_eq!(&pixel_at(&c0, 100, 68)[..3], &[255, 255, 255]);
        // page 1 strips top red border (y=12 is blue row 2) and keeps bottom red border at y=62
        assert_eq!(&pixel_at(&c1, 100, 12)[..3], &[0, 0, 204]);
        assert_eq!(&pixel_at(&c1, 100, 62)[..3], &[255, 0, 0]);
    }

    #[test]
    fn paged_media_parity_blank_pages_break_combine_and_orphans_supports() {
        let doc = Document::parse(
            r#"<!doctype html><html><body>
                <div id="cover"></div>
                <div class="outer-avoid"><div id="chap"></div></div>
            </body></html>"#,
        )
        .expect("doc");
        // inner break-before: right beats outer break-before: avoid via BreakEdge::combine,
        // inserting a :blank left page (index 1) so #chap lands on right page (index 2)
        let sheet = Stylesheet::parse(
            r#"
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 160px 100px; margin: 10px; background: #ffffff; }
            @page :blank { background: #dddddd; }
            #cover { height: 30px; background: #ff0000; }
            .outer-avoid { break-before: avoid; }
            #chap { height: 30px; background: #00aa00; break-before: right; }
            "#,
        )
        .expect("sheet");
        let pages = LayoutDocument::paginate(
            &doc,
            &sheet,
            Size {
                width: 160.0,
                height: 100.0,
            },
        );
        assert_eq!(pages.len(), 3);
        let c1 = pages[1].paint();
        let c2 = pages[2].paint();
        assert_eq!(&pixel_at(&c1, 40, 40)[..3], &[221, 221, 221]);
        assert_eq!(&pixel_at(&c2, 40, 20)[..3], &[0, 170, 0]);

        let mut host = open_host(
            r#"<!doctype html><html><body><div id="out"></div><script>
                document.getElementById("out").textContent = [
                    CSS.supports("orphans", "3"),
                    CSS.supports("widows", "4"),
                    CSS.supports("orphans", "0"),
                    CSS.supports("widows", "-2"),
                    CSS.supports("orphans", "1.5")
                ].join(",");
            </script></body></html>"#,
            VIEWPORT,
        );
        let _ = render_frame(&mut host);
        assert_eq!(text_of(&mut host, "out"), "true,true,false,false,false");
    }
}

mod css_scope_and_nesting_polish {
    use super::*;

    #[test]
    fn scope_limit_colon_scope_excludes_root_vs_descendant_donut_reentry() {
        assert_script_pass(
            r#"<style>
                @scope (.card) to (:scope.disabled) {
                    :scope { padding-left: 20px; }
                    p { color: rgb(0, 128, 0); }
                }
                @scope (.panel) to (.panel) {
                    .tag { padding-top: 16px; }
                }
            </style>
            <div id="active" class="card"><p id="p_ok">ok</p></div>
            <div id="blocked" class="card disabled"><p id="p_no">no</p></div>
            <div class="panel">
                <span id="outer_tag" class="tag">o</span>
                <div class="panel"><span id="inner_tag" class="tag">i</span></div>
            </div>
            <p id="out"></p>
            <script>
                const a = getComputedStyle(document.getElementById("active")).paddingLeft;
                const b = getComputedStyle(document.getElementById("blocked")).paddingLeft;
                const pOk = getComputedStyle(document.getElementById("p_ok")).color;
                const pNo = getComputedStyle(document.getElementById("p_no")).color;
                const oTag = getComputedStyle(document.getElementById("outer_tag")).paddingTop;
                const iTag = getComputedStyle(document.getElementById("inner_tag")).paddingTop;
                // nested .panel creates a fresh scope root, so inner_tag matches inside its own .panel scope
                const ok = a === "20px" && b === "0px"
                    && pOk === "rgb(0, 128, 0)" && pNo === "rgb(0, 0, 0)"
                    && oTag === "16px" && iTag === "16px";
                document.getElementById("out").textContent = ok ? "PASS" : `${a}|${b}|${pOk}|${pNo}|${oTag}|${iTag}`;
            </script>"#,
        );
    }

    #[test]
    fn scope_proximity_tie_breaking_specificity_layers_and_important() {
        assert_script_pass(
            r#"<style>
                @layer low, high;
                /* inner scope written before outer scope still wins via proximity */
                @scope (.inner) { p { color: rgb(0, 128, 0); } }
                @scope (.outer) { p { color: rgb(255, 0, 0); } }
                /* higher specificity beats closer proximity */
                @scope (.outer) { p.hi { padding-left: 30px; } }
                @scope (.inner) { p { padding-left: 10px; } }
                /* higher cascade layer beats closer proximity; !important reverses layers */
                @layer high {
                    @scope (.outer) { p { padding-top: 24px; margin-left: 40px !important; } }
                }
                @layer low {
                    @scope (.inner) { p { padding-top: 8px; margin-left: 12px !important; } }
                }
            </style>
            <div class="outer"><div class="inner"><p id="t" class="hi">x</p></div></div>
            <p id="out"></p>
            <script>
                const cs = getComputedStyle(document.getElementById("t"));
                const ok = cs.color === "rgb(0, 128, 0)"
                    && cs.paddingLeft === "30px"
                    && cs.paddingTop === "24px"
                    && cs.marginLeft === "12px";
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    c: cs.color, pl: cs.paddingLeft, pt: cs.paddingTop, ml: cs.marginLeft
                });
            </script>"#,
        );
    }

    #[test]
    fn scope_with_nested_media_supports_and_container_conditional_rules() {
        assert_script_pass(
            r#"<style>
                #box { container-type: inline-size; width: 240px; }
                @scope (.card) to (.stop) {
                    @media (min-width: 100px) {
                        padding-left: 14px;
                        > p { color: rgb(0, 0, 255); }
                    }
                    @supports (display: grid) {
                        & .badge { padding-top: 18px; }
                    }
                    @container (min-width: 200px) {
                        .badge { margin-left: 22px; }
                    }
                }
            </style>
            <div id="box">
                <div id="c" class="card">
                    <p id="p">hi</p>
                    <span id="b" class="badge">ok</span>
                    <div class="stop"><span id="s" class="badge">no</span></div>
                </div>
            </div>
            <p id="out"></p>
            <script>
                const c = getComputedStyle(document.getElementById("c"));
                const p = getComputedStyle(document.getElementById("p"));
                const b = getComputedStyle(document.getElementById("b"));
                const s = getComputedStyle(document.getElementById("s"));
                const ok = c.paddingLeft === "14px"
                    && p.color === "rgb(0, 0, 255)"
                    && b.paddingTop === "18px"
                    && b.marginLeft === "22px"
                    && s.paddingTop === "0px"
                    && s.marginLeft === "0px";
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    c: c.paddingLeft, p: p.color, b: [b.paddingTop, b.marginLeft], s: [s.paddingTop, s.marginLeft]
                });
            </script>"#,
        );
    }

    #[test]
    fn scope_nested_inside_style_rule_and_nested_scope_inside_scope() {
        assert_script_pass(
            r#"<style>
                .outer {
                    @scope (.inner) to (.hole) {
                        p { color: rgb(0, 128, 0); }
                    }
                    @scope (&) to (.stop) {
                        > span { padding-left: 16px; }
                    }
                }
                @scope (.a) {
                    @scope (.b) to (.cut) {
                        em { padding-top: 12px; }
                    }
                }
            </style>
            <div class="outer">
                <span id="s_in">s</span>
                <div class="inner"><p id="p_in">in</p><div class="hole"><p id="p_hole">out</p></div></div>
                <div class="stop"><span id="s_out">no</span></div>
            </div>
            <div class="inner"><p id="p_outside">no</p></div>
            <div class="a"><div class="b"><em id="e_in">yes</em><div class="cut"><em id="e_cut">no</em></div></div></div>
            <div class="b"><em id="e_out">no</em></div>
            <p id="out"></p>
            <script>
                const g = (id, prop) => getComputedStyle(document.getElementById(id))[prop];
                const ok = g("p_in", "color") === "rgb(0, 128, 0)"
                    && g("p_hole", "color") === "rgb(0, 0, 0)"
                    && g("p_outside", "color") === "rgb(0, 0, 0)"
                    && g("s_in", "paddingLeft") === "16px"
                    && g("s_out", "paddingLeft") === "0px"
                    && g("e_in", "paddingTop") === "12px"
                    && g("e_cut", "paddingTop") === "0px"
                    && g("e_out", "paddingTop") === "0px";
                document.getElementById("out").textContent = ok ? "PASS" : [
                    g("p_in", "color"), g("p_hole", "color"), g("p_outside", "color"),
                    g("s_in", "paddingLeft"), g("s_out", "paddingLeft"),
                    g("e_in", "paddingTop"), g("e_cut", "paddingTop"), g("e_out", "paddingTop")
                ].join("|");
            </script>"#,
        );
    }

    #[test]
    fn css_nesting_interleaved_declarations_preserve_source_order() {
        assert_script_pass(
            r#"<style>
                .card {
                    color: rgb(255, 0, 0);
                    @media (min-width: 1px) {
                        color: rgb(0, 0, 255);
                        padding-left: 10px;
                    }
                    color: rgb(0, 128, 0);
                }
                @scope (.box) {
                    padding-top: 5px;
                    :where(:scope) { padding-top: 15px; margin-left: 8px; }
                    padding-top: 25px;
                }
            </style>
            <div id="c" class="card">x</div>
            <div id="b" class="box">y</div>
            <p id="out"></p>
            <script>
                const c = getComputedStyle(document.getElementById("c"));
                const b = getComputedStyle(document.getElementById("b"));
                const ok = c.color === "rgb(0, 128, 0)"
                    && c.paddingLeft === "10px"
                    && b.paddingTop === "25px"
                    && b.marginLeft === "8px";
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    c: [c.color, c.paddingLeft], b: [b.paddingTop, b.marginLeft]
                });
            </script>"#,
        );
    }

    #[test]
    fn css_nesting_ampersand_compounds_doubled_specificity_and_combinators() {
        assert_script_pass(
            r#"<style>
                .item {
                    div& { padding-left: 14px; }
                    && { color: rgb(0, 128, 0); }
                    & + & { padding-top: 18px; }
                    &:not(.skip) { margin-left: 12px; }
                }
                .item.hi { color: rgb(255, 0, 0); }
                .box {
                    :has(> &) { padding-right: 20px; }
                }
            </style>
            <div id="host"><div id="i1" class="item hi">1</div><div id="i2" class="item skip">2</div><div class="box"></div></div>
            <p id="out"></p>
            <script>
                const i1 = getComputedStyle(document.getElementById("i1"));
                const i2 = getComputedStyle(document.getElementById("i2"));
                const host = getComputedStyle(document.getElementById("host"));
                // && has specificity (0,2,0) equal to .item.hi; .item.hi appears later so red wins on color,
                // while div& (0,1,1), & + &, :not(.skip), and :has(> &) all match cleanly
                const ok = i1.paddingLeft === "14px"
                    && i1.color === "rgb(255, 0, 0)"
                    && i1.marginLeft === "12px"
                    && i2.paddingTop === "18px"
                    && i2.marginLeft === "0px"
                    && host.paddingRight === "20px";
                document.getElementById("out").textContent = ok ? "PASS" : JSON.stringify({
                    i1: [i1.paddingLeft, i1.color, i1.marginLeft],
                    i2: [i2.paddingTop, i2.marginLeft],
                    host: host.paddingRight
                });
            </script>"#,
        );
    }

    #[test]
    fn css_nesting_top_level_ampersand_and_invalid_type_after_ampersand() {
        assert_script_pass(
            r#"<style>
                & { padding-left: 15px; }
                .box {
                    padding-top: 10px;
                    &div { padding-top: 99px; }
                    div& { margin-left: 24px; }
                }
            </style>
            <div id="b" class="box">x</div>
            <p id="out"></p>
            <script>
                const root = getComputedStyle(document.documentElement);
                const b = getComputedStyle(document.getElementById("b"));
                const ok = root.paddingLeft === "15px"
                    && b.paddingTop === "10px"
                    && b.marginLeft === "24px";
                document.getElementById("out").textContent = ok ? "PASS" : `${root.paddingLeft}|${b.paddingTop}|${b.marginLeft}`;
            </script>"#,
        );
    }

    #[test]
    fn css_nesting_forgiving_is_drops_pseudo_elements_from_parent_list() {
        assert_script_pass(
            r#"<style>
                .good, .ignored::before {
                    & .child { padding-left: 28px; color: rgb(0, 128, 0); }
                }
            </style>
            <div class="good"><span id="c" class="child">ok</span></div>
            <p id="out"></p>
            <script>
                const cs = getComputedStyle(document.getElementById("c"));
                const ok = cs.paddingLeft === "28px" && cs.color === "rgb(0, 128, 0)";
                document.getElementById("out").textContent = ok ? "PASS" : `${cs.paddingLeft}|${cs.color}`;
            </script>"#,
        );
    }
}

mod css_view_transitions_dynamic_api_and_animation {
    use super::*;

    struct BoxInfo {
        rect: ceri_engine::Rect,
        opacity: f32,
    }

    fn find_box_tag(layout: &LayoutDocument, tag: &str) -> Option<BoxInfo> {
        let mut stack = vec![&layout.root];
        while let Some(b) = stack.pop() {
            if b.tag == tag {
                return Some(BoxInfo {
                    rect: b.rect,
                    opacity: b.opacity,
                });
            }
            for child in b.children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    fn find_box_id(doc: &Document, layout: &LayoutDocument, id: &str) -> BoxInfo {
        let node = doc.find_element_by_id(id).expect(id);
        let mut stack = vec![&layout.root];
        while let Some(b) = stack.pop() {
            if b.node == node {
                return BoxInfo {
                    rect: b.rect,
                    opacity: b.opacity,
                };
            }
            for child in b.children.iter().rev() {
                stack.push(child);
            }
        }
        panic!("missing layout box for #{id}");
    }

    #[test]
    fn begin_view_transition_lifecycle_status_progress_and_polling() {
        let sheet = Stylesheet::parse(
            ":root { view-transition-name: none; } #box { width: 40px; height: 40px; background: #ff0000; view-transition-name: box; }",
        )
        .expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='box'></div></body></html>").expect("doc");
        let vp = Size {
            width: 160.0,
            height: 100.0,
        };
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false)
            .capture_view_transition_snapshots()
            .expect("old");
        let id = doc.begin_view_transition(100, old).expect("begin");
        assert_eq!(id, 1);
        assert_eq!(doc.view_transition_id(), Some(1));
        assert_eq!(doc.view_transition_phase_name(), "updating-dom");
        assert!(doc.is_view_transition_in_flight());
        assert_eq!(doc.view_transition_progress(100), 0.0);

        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 120, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition_new_state(new, 120, Some(200))
            .expect("activate");
        let status = doc.view_transition_status(220).expect("status");
        assert_eq!(status.id, 1);
        assert_eq!(status.phase_name(), "animating");
        assert_eq!(status.elapsed_ms, 100);
        assert_eq!(status.duration_ms, 200);
        assert!((status.progress - 0.5).abs() < 0.01);
        assert_eq!(status.group_names, vec!["box".to_string()]);
        assert_eq!(doc.poll_view_transition_phase_name(220), "animating");
        assert_eq!(doc.poll_view_transition_phase_name(320), "finished");
        assert!(!doc.is_view_transition_in_flight());
        assert_eq!(doc.view_transition_progress(400), 1.0);
        assert!(doc.view_transition_group_names().is_empty());
    }

    #[test]
    fn begin_view_transition_supersedes_in_flight_transition() {
        let sheet = Stylesheet::parse(
            ":root { view-transition-name: none; } #a { width: 30px; height: 30px; view-transition-name: a; }",
        )
        .expect("sheet");
        let mut doc = Document::parse("<html><body><div id='a'></div></body></html>").expect("doc");
        let vp = Size {
            width: 120.0,
            height: 80.0,
        };
        let old1 = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old1");
        let id1 = doc.begin_view_transition(0, old1).expect("first");
        let new1 = LayoutDocument::layout_at(&doc, &sheet, vp, 10, false)
            .capture_view_transition_snapshots()
            .expect("new1");
        doc.activate_view_transition_new_state(new1, 10, Some(300))
            .expect("act1");

        let old2 = LayoutDocument::layout_at(&doc, &sheet, vp, 50, false)
            .capture_view_transition_snapshots()
            .expect("old2");
        let id2 = doc.begin_view_transition(50, old2).expect("second");
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(doc.view_transition_id(), Some(2));
        assert_eq!(doc.view_transition_phase_name(), "updating-dom");
    }

    #[test]
    fn view_transition_types_and_active_pseudo_classes() {
        let css = r#"
            :root { view-transition-name: none; }
            #marker { width: 20px; height: 20px; }
            :root:active-view-transition #marker { width: 60px; }
            :root:active-view-transition-type(slide, forward) #marker { height: 70px; }
            :root:active-view-transition-type(back) #marker { height: 99px; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='marker'></div></body></html>").expect("doc");
        let vp = Size {
            width: 200.0,
            height: 150.0,
        };
        let idle = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false);
        assert_eq!(find_box_id(&doc, &idle, "marker").rect.width, 20.0);
        assert_eq!(find_box_id(&doc, &idle, "marker").rect.height, 20.0);

        doc.begin_view_transition_with_types(0, vec!["forward".to_string()], Vec::new())
            .expect("begin typed");
        assert_eq!(doc.view_transition_types(), &["forward".to_string()]);
        assert!(doc.has_view_transition_type("forward"));
        assert!(!doc.has_view_transition_type("back"));
        let active = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false);
        assert_eq!(find_box_id(&doc, &active, "marker").rect.width, 60.0);
        assert_eq!(find_box_id(&doc, &active, "marker").rect.height, 70.0);

        doc.skip_view_transition();
        let after = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false);
        assert_eq!(find_box_id(&doc, &after, "marker").rect.width, 20.0);
        assert_eq!(find_box_id(&doc, &after, "marker").rect.height, 20.0);
    }

    #[test]
    fn view_transition_group_border_radius_morph_interpolation() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            body { background: #ffffff; }
            #card {
                position: absolute; left: 10px; top: 10px; width: 60px; height: 60px;
                background: #ff0000; border-radius: 0px; view-transition-name: card;
            }
            ::view-transition-group(card) { animation-duration: 200ms; animation-timing-function: linear; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='card'></div></body></html>").expect("doc");
        let vp = Size {
            width: 140.0,
            height: 100.0,
        };
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.begin_view_transition(0, old).expect("begin");

        let card = doc.find_element_by_id("card").expect("card");
        doc.set_style_property(card, "border-radius", "30px".to_string());
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition_new_state(new, 0, Some(200))
            .expect("activate");

        let mid = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false);
        let group = find_box_tag(&mid, "::view-transition-group(card)").expect("group");
        assert!((group.rect.width - 60.0).abs() < 0.5);
        let canvas = mid.paint();
        // corner pixel at (11, 11) is clipped outside the morphed 15px radius while center is filled
        let corner = pixel_at(&canvas, 11, 11);
        let center = pixel_at(&canvas, 40, 40);
        assert_eq!(
            &corner[..3],
            &[255, 255, 255],
            "corner clipped by morphed radius"
        );
        assert!(center[0] > 200 && center[1] < 20, "center painted red");
    }

    #[test]
    fn view_transition_animation_name_none_suppresses_ua_morph_and_fade() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            #hero {
                position: absolute; left: 10px; top: 10px; width: 40px; height: 40px;
                background: #ff0000; view-transition-name: hero;
            }
            ::view-transition-group(hero) { animation-name: none; animation-duration: 200ms; }
            ::view-transition-old(hero) { animation-name: none; opacity: 0.75; }
            ::view-transition-new(hero) { animation-name: none; opacity: 0.25; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='hero'></div></body></html>").expect("doc");
        let vp = Size {
            width: 200.0,
            height: 100.0,
        };
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.begin_view_transition(0, old).expect("begin");

        let hero = doc.find_element_by_id("hero").expect("hero");
        doc.set_style_property(hero, "left", "120px".to_string());
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition_new_state(new, 0, Some(200))
            .expect("activate");

        let mid = LayoutDocument::layout_at(&doc, &sheet, vp, 50, false);
        let group = find_box_tag(&mid, "::view-transition-group(hero)").expect("group");
        let old_b = find_box_tag(&mid, "::view-transition-old(hero)").expect("old");
        let new_b = find_box_tag(&mid, "::view-transition-new(hero)").expect("new");
        assert!(
            (group.rect.x - 120.0).abs() < 0.5,
            "animation-name: none snaps group to new rect"
        );
        assert!((old_b.opacity - 0.75).abs() < 0.01);
        assert!((new_b.opacity - 0.25).abs() < 0.01);
    }

    #[test]
    fn view_transition_delay_and_custom_duration_inheritance_and_max_duration() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            #a { position: absolute; left: 0px; top: 0px; width: 30px; height: 30px; view-transition-name: a; }
            #b { position: absolute; left: 0px; top: 40px; width: 30px; height: 30px; view-transition-name: b; }
            ::view-transition-group(a) { animation-delay: 100ms; animation-duration: 200ms; animation-timing-function: linear; }
            ::view-transition-group(b) { animation-duration: 450ms; animation-timing-function: linear; }
            ::view-transition-image-pair(a) { animation-delay: inherit; animation-duration: inherit; animation-timing-function: inherit; }
            ::view-transition-old(a), ::view-transition-new(a) { animation-delay: inherit; animation-duration: inherit; animation-timing-function: inherit; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='a'></div><div id='b'></div></body></html>")
                .expect("doc");
        let vp = Size {
            width: 200.0,
            height: 120.0,
        };
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.begin_view_transition(0, old).expect("begin");
        let a = doc.find_element_by_id("a").expect("a");
        doc.set_style_property(a, "left", "100px".to_string());
        let new_lay = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false);
        let new = new_lay.capture_view_transition_snapshots().expect("new");
        doc.activate_view_transition_new_state(new, 0, None)
            .expect("activate");
        let max_dur = sheet.view_transition_max_duration(&doc, 0);
        assert_eq!(max_dur, 450);
        doc.set_view_transition_duration(max_dur);

        // during 100ms delay, group a remains at x=0 and old opacity stays 1
        let at_50 = LayoutDocument::layout_at(&doc, &sheet, vp, 50, false);
        assert!(
            (find_box_tag(&at_50, "::view-transition-group(a)")
                .expect("g")
                .rect
                .x)
                .abs()
                < 0.5
        );
        assert!(
            (find_box_tag(&at_50, "::view-transition-old(a)")
                .expect("o")
                .opacity
                - 1.0)
                .abs()
                < 0.01
        );

        // at 200ms (halfway through 100..300), group a is at x=50 and old opacity is 0.5
        let at_200 = LayoutDocument::layout_at(&doc, &sheet, vp, 200, false);
        assert!(
            (find_box_tag(&at_200, "::view-transition-group(a)")
                .expect("g")
                .rect
                .x
                - 50.0)
                .abs()
                < 1.0
        );
        assert!(
            (find_box_tag(&at_200, "::view-transition-old(a)")
                .expect("o")
                .opacity
                - 0.5)
                .abs()
                < 0.02
        );
        assert_eq!(doc.poll_view_transition_phase_name(400), "animating");
        assert_eq!(doc.poll_view_transition_phase_name(450), "finished");
    }

    #[test]
    fn view_transition_custom_keyframes_on_old_new_and_group() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            body { background: #ffffff; }
            #hero {
                position: absolute; left: 20px; top: 20px; width: 40px; height: 40px;
                background: #ff0000; view-transition-name: hero;
            }
            @keyframes fade-half { from { opacity: 1; } to { opacity: 0.2; } }
            @keyframes slide-right { from { transform: translateX(0px); } to { transform: translateX(60px); } }
            ::view-transition-old(hero) { animation: fade-half 200ms linear both; }
            ::view-transition-new(hero) { animation: slide-right 200ms linear both; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='hero'></div></body></html>").expect("doc");
        let vp = Size {
            width: 180.0,
            height: 100.0,
        };
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.begin_view_transition(0, old).expect("begin");
        let hero = doc.find_element_by_id("hero").expect("hero");
        doc.set_style_property(hero, "background", "#0000ff".to_string());
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition_new_state(new, 0, Some(200))
            .expect("activate");

        let mid = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false);
        let old_b = find_box_tag(&mid, "::view-transition-old(hero)").expect("old");
        assert!(
            (old_b.opacity - 0.6).abs() < 0.02,
            "custom keyframe opacity expected ~0.6, got {}",
            old_b.opacity
        );
        let canvas = mid.paint();
        // new blue box shifted +30px to x=50..90 so x=75 has blue component
        let shifted = pixel_at(&canvas, 75, 40);
        assert!(
            shifted[2] > 200 && shifted[0] < 30,
            "expected shifted blue at x=75, got {shifted:?}"
        );
    }

    #[test]
    fn view_transition_object_fit_contain_letterboxes_snapshot() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            body { background: #ffffff; }
            #hero {
                position: absolute; left: 0px; top: 0px; width: 40px; height: 20px;
                background: #ff0000; view-transition-name: hero;
            }
            ::view-transition-group(hero) { animation-duration: 200ms; animation-timing-function: linear; }
            ::view-transition-old(hero) { height: 100%; object-fit: contain; animation-name: none; opacity: 1; }
            ::view-transition-new(hero) { display: none; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='hero'></div></body></html>").expect("doc");
        let vp = Size {
            width: 120.0,
            height: 120.0,
        };
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.begin_view_transition(0, old).expect("begin");
        let hero = doc.find_element_by_id("hero").expect("hero");
        doc.set_style_property(hero, "width", "80px".to_string());
        doc.set_style_property(hero, "height", "80px".to_string());
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition_new_state(new, 0, Some(200))
            .expect("activate");

        // at t=200ms group is 80x80; 2:1 snapshot contained inside 80x80 occupies y=20..60
        let end = LayoutDocument::layout_at(&doc, &sheet, vp, 200, false);
        let canvas = end.paint();
        let top_bar = pixel_at(&canvas, 40, 5);
        let middle = pixel_at(&canvas, 40, 40);
        let bottom_bar = pixel_at(&canvas, 40, 75);
        assert_eq!(
            &top_bar[..3],
            &[255, 255, 255],
            "top letterbox must stay white"
        );
        assert!(
            middle[0] > 230 && middle[1] < 20,
            "middle must be red snapshot"
        );
        assert_eq!(
            &bottom_bar[..3],
            &[255, 255, 255],
            "bottom letterbox must stay white"
        );
    }

    #[test]
    fn view_transition_explicit_leaf_dimensions_and_pair_isolation() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            #hero {
                position: absolute; left: 10px; top: 10px; width: 80px; height: 60px;
                background: #00aa00; view-transition-name: hero;
            }
            ::view-transition-old(hero) { width: 50%; height: 30px; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='hero'></div></body></html>").expect("doc");
        let vp = Size {
            width: 160.0,
            height: 100.0,
        };
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.begin_view_transition(0, old).expect("begin");
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition_new_state(new, 0, Some(200))
            .expect("activate");

        let mid = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false);
        let old_b = find_box_tag(&mid, "::view-transition-old(hero)").expect("old");
        let new_b = find_box_tag(&mid, "::view-transition-new(hero)").expect("new");
        assert!((old_b.rect.width - 40.0).abs() < 0.5);
        assert!((old_b.rect.height - 30.0).abs() < 0.5);
        assert!((new_b.rect.width - 80.0).abs() < 0.5);
        assert!((new_b.rect.height - 60.0).abs() < 0.5);
    }

    #[test]
    fn view_transition_reduced_motion_snaps_immediately() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            #hero { position: absolute; left: 0px; top: 0px; width: 40px; height: 40px; view-transition-name: hero; }
            ::view-transition-group(hero) { animation-duration: 500ms; animation-timing-function: linear; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc =
            Document::parse("<html><body><div id='hero'></div></body></html>").expect("doc");
        let vp = Size {
            width: 200.0,
            height: 80.0,
        };
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, true)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.begin_view_transition(0, old).expect("begin");
        let hero = doc.find_element_by_id("hero").expect("hero");
        doc.set_style_property(hero, "left", "100px".to_string());
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, true)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition_new_state(new, 0, Some(500))
            .expect("activate");

        let snap = LayoutDocument::layout_at(&doc, &sheet, vp, 10, true);
        let group = find_box_tag(&snap, "::view-transition-group(hero)").expect("group");
        let old_b = find_box_tag(&snap, "::view-transition-old(hero)").expect("old");
        let new_b = find_box_tag(&snap, "::view-transition-new(hero)").expect("new");
        assert!((group.rect.x - 100.0).abs() < 0.5);
        assert!(old_b.opacity <= 0.01);
        assert!((new_b.opacity - 1.0).abs() < 0.01);
    }

    #[test]
    fn view_transition_duplicate_name_in_begin_and_activate_skips_cleanly() {
        let css = ":root { view-transition-name: none; } #a { width: 20px; height: 20px; view-transition-name: dup; }";
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc = Document::parse("<html><body><div id='a'></div></body></html>").expect("doc");
        let vp = Size {
            width: 100.0,
            height: 100.0,
        };
        let one = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("one");
        let mut dup_list = one.clone();
        dup_list.extend(one.clone());
        assert_eq!(
            doc.begin_view_transition(0, dup_list.clone()).unwrap_err(),
            "duplicate view-transition-name"
        );
        assert_eq!(doc.view_transition_phase_name(), "skipped");

        doc.begin_view_transition(10, one).expect("begin ok");
        assert_eq!(
            doc.activate_view_transition_new_state(dup_list, 10, None)
                .unwrap_err(),
            "duplicate view-transition-name"
        );
        assert_eq!(doc.view_transition_phase_name(), "skipped");
    }

    #[test]
    fn view_transition_multiple_named_groups_preserve_order_and_independent_timings() {
        let css = r#"
            * { margin: 0; padding: 0; }
            :root { view-transition-name: none; }
            #g1 { position: absolute; left: 0px; top: 0px; width: 20px; height: 20px; view-transition-name: first; }
            #g2 { position: absolute; left: 0px; top: 30px; width: 20px; height: 20px; view-transition-name: second; }
            #g3 { position: absolute; left: 0px; top: 60px; width: 20px; height: 20px; view-transition-name: third; }
            ::view-transition-group(first) { animation-duration: 100ms; animation-timing-function: linear; }
            ::view-transition-group(second) { animation-duration: 200ms; animation-timing-function: linear; }
            ::view-transition-group(third) { animation-duration: 400ms; animation-timing-function: linear; }
        "#;
        let sheet = Stylesheet::parse(css).expect("sheet");
        let mut doc = Document::parse(
            "<html><body><div id='g1'></div><div id='g2'></div><div id='g3'></div></body></html>",
        )
        .expect("doc");
        let vp = Size {
            width: 200.0,
            height: 120.0,
        };
        let old = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("old");
        doc.begin_view_transition(0, old).expect("begin");
        for id in ["g1", "g2", "g3"] {
            let n = doc.find_element_by_id(id).expect(id);
            doc.set_style_property(n, "left", "100px".to_string());
        }
        let new = LayoutDocument::layout_at(&doc, &sheet, vp, 0, false)
            .capture_view_transition_snapshots()
            .expect("new");
        doc.activate_view_transition_new_state(new, 0, Some(400))
            .expect("activate");
        assert_eq!(
            doc.view_transition_group_names(),
            vec![
                "first".to_string(),
                "second".to_string(),
                "third".to_string()
            ]
        );

        let at_100 = LayoutDocument::layout_at(&doc, &sheet, vp, 100, false);
        let x1 = find_box_tag(&at_100, "::view-transition-group(first)")
            .expect("1")
            .rect
            .x;
        let x2 = find_box_tag(&at_100, "::view-transition-group(second)")
            .expect("2")
            .rect
            .x;
        let x3 = find_box_tag(&at_100, "::view-transition-group(third)")
            .expect("3")
            .rect
            .x;
        assert!((x1 - 100.0).abs() < 0.5);
        assert!((x2 - 50.0).abs() < 1.0);
        assert!((x3 - 25.0).abs() < 1.0);
    }
}

mod css_shapes_level_1 {
    use super::*;

    struct BoxRect {
        rect: ceri_engine::Rect,
    }

    fn find_box_id(doc: &Document, layout: &LayoutDocument, id: &str) -> BoxRect {
        let node = doc.find_element_by_id(id).expect(id);
        let mut stack = vec![&layout.root];
        while let Some(b) = stack.pop() {
            if b.node == node {
                return BoxRect { rect: b.rect };
            }
            for child in b.children.iter().rev() {
                stack.push(child);
            }
        }
        panic!("missing layout box for #{id}");
    }

    fn layout_html(html: &str, width: f32, height: f32) -> (Document, LayoutDocument) {
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, Size { width, height });
        (doc, laid)
    }

    #[test]
    fn shape_outside_and_shape_margin_supports_and_validation() {
        assert_script_pass(
            r#"<div id="out"></div>
            <script>
                const checks = [
                    CSS.supports("shape-outside", "none"),
                    CSS.supports("shape-outside", "margin-box"),
                    CSS.supports("shape-outside", "border-box"),
                    CSS.supports("shape-outside", "padding-box"),
                    CSS.supports("shape-outside", "content-box"),
                    CSS.supports("shape-outside", "circle(50%)"),
                    CSS.supports("shape-outside", "circle(40px at 30% 50%) content-box"),
                    CSS.supports("shape-outside", "ellipse(50px 30px at left top)"),
                    CSS.supports("shape-outside", "inset(10px 20px round 8px)"),
                    CSS.supports("shape-outside", "polygon(0 0, 100% 50%, 0 100%)"),
                    !CSS.supports("shape-outside", "circle(-10px)"),
                    !CSS.supports("shape-outside", "fill-box"),
                    !CSS.supports("shape-outside", "path('M0 0 L10 10 Z')"),
                    CSS.supports("shape-margin", "0px"),
                    CSS.supports("shape-margin", "12px"),
                    CSS.supports("shape-margin", "10%"),
                    !CSS.supports("shape-margin", "-4px")
                ];
                document.getElementById("out").textContent = checks.every(Boolean) ? "PASS" : JSON.stringify(checks);
            </script>"#,
        );
    }

    #[test]
    fn shape_outside_circle_wraps_lines_along_curved_edge() {
        let html = r#"<!doctype html><style>
            * { margin: 0; padding: 0; }
            #wrap { width: 300px; font-size: 16px; line-height: 20px; }
            #f { float: left; width: 100px; height: 100px; shape-outside: circle(50%); }
            .tok { display: inline-block; vertical-align: top; width: 20px; height: 16px; }
        </style>
        <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span><br><span id="l1" class="tok"></span><br><span id="l2" class="tok"></span><br><span id="l3" class="tok"></span><br><span id="l4" class="tok"></span></div>"#;
        let (doc, laid) = layout_html(html, 300.0, 200.0);
        let xs: Vec<f32> = ["l0", "l1", "l2", "l3", "l4"]
            .iter()
            .map(|id| find_box_id(&doc, &laid, id).rect.x)
            .collect();
        // equator line l2 (y=40..60) touches circle radius x=100; top l0 (y=0..20) and bottom l4 (y=80..100) have x=90
        assert!(
            (xs[2] - 100.0).abs() < 1.0,
            "equator x expected ~100, got {xs:?}"
        );
        assert!(
            (xs[0] - 90.0).abs() < 1.5,
            "top arc x expected ~90, got {xs:?}"
        );
        assert!(
            (xs[4] - 90.0).abs() < 1.5,
            "bottom arc x expected ~90, got {xs:?}"
        );
        assert!(
            xs[0] < xs[2] && xs[4] < xs[2],
            "lines must curve inward at top and bottom: {xs:?}"
        );
    }

    #[test]
    fn shape_outside_circle_right_float_and_at_position() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #wrap { width: 200px; font-size: 16px; line-height: 20px; text-align: right; }
            #f { float: right; width: 100px; height: 100px; shape-outside: circle(50px at 100% 50%); }
            .tok { display: inline-block; width: 20px; height: 16px; }
        </style>
        <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span><br><span id="l2" class="tok"></span><br><span id="l4" class="tok"></span></div>"#;
        let (doc, laid) = layout_html(html, 200.0, 160.0);
        let r0 = find_box_id(&doc, &laid, "l0").rect.right();
        let r2 = find_box_id(&doc, &laid, "l2").rect.right();
        // circle centered at (200, 50) radius 50: y=0..20 rightmost edge is 200 - 40 = 160; y=20..40 is 200 - 49 = 151
        assert!(
            r0 > r2,
            "top right-aligned line should extend farther right than deeper arc: r0={r0} r2={r2}"
        );
        assert!((r0 - 160.0).abs() < 2.0, "expected r0 ~160, got {r0}");
    }

    #[test]
    fn shape_outside_ellipse_wraps_lines_asymmetrically() {
        let html = r#"<!doctype html><style>
            * { margin: 0; padding: 0; }
            #wrap { width: 300px; font-size: 16px; line-height: 20px; }
            #f { float: left; width: 100px; height: 100px; shape-outside: ellipse(80px 30px at 0px 50px); }
            .tok { display: inline-block; vertical-align: top; width: 20px; height: 16px; }
        </style>
        <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span><br><span id="l1" class="tok"></span><br><span id="l2" class="tok"></span><br><span id="l3" class="tok"></span><br><span id="l4" class="tok"></span></div>"#;
        let (doc, laid) = layout_html(html, 300.0, 200.0);
        let xs: Vec<f32> = ["l0", "l1", "l2", "l3", "l4"]
            .iter()
            .map(|id| find_box_id(&doc, &laid, id).rect.x)
            .collect();
        // ellipse vertical span is y=20..80 so l0 (y=0..20) and l4 (y=80..100) have zero inset
        assert!(
            xs[0] < 0.5,
            "line above ellipse must start at x=0, got {xs:?}"
        );
        assert!(
            xs[4] < 0.5,
            "line below ellipse must start at x=0, got {xs:?}"
        );
        assert!(
            (xs[2] - 80.0).abs() < 1.0,
            "equator line must wrap at rx=80, got {xs:?}"
        );
    }

    #[test]
    fn shape_outside_inset_with_border_radius_and_offsets() {
        let html = r#"<!doctype html><style>
            * { margin: 0; padding: 0; }
            #wrap { width: 300px; font-size: 16px; line-height: 20px; }
            #f { float: left; width: 100px; height: 100px; shape-outside: inset(20px 30px 20px 0px round 20px); }
            .tok { display: inline-block; vertical-align: top; width: 20px; height: 16px; }
        </style>
        <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span><br><span id="l1" class="tok"></span><br><span id="l2" class="tok"></span><br><span id="l3" class="tok"></span><br><span id="l4" class="tok"></span></div>"#;
        let (doc, laid) = layout_html(html, 300.0, 200.0);
        let xs: Vec<f32> = ["l0", "l1", "l2", "l3", "l4"]
            .iter()
            .map(|id| find_box_id(&doc, &laid, id).rect.x)
            .collect();
        assert!(
            xs[0] < 0.5,
            "above inset top=20px must have 0 inset, got {xs:?}"
        );
        assert!(
            (xs[2] - 70.0).abs() < 1.0,
            "middle inset right=30px must inset 70px, got {xs:?}"
        );
        assert!(
            xs[4] < 0.5,
            "below inset bottom=80px must have 0 inset, got {xs:?}"
        );
    }

    #[test]
    fn shape_outside_polygon_triangle_diagonal_line_wrapping() {
        let html = r#"<!doctype html><style>
            * { margin: 0; padding: 0; }
            #wrap { width: 300px; font-size: 16px; line-height: 20px; }
            #f { float: left; width: 100px; height: 100px; shape-outside: polygon(0 0, 100px 0, 0 100px); }
            .tok { display: inline-block; vertical-align: top; width: 20px; height: 16px; }
        </style>
        <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span><br><span id="l1" class="tok"></span><br><span id="l2" class="tok"></span><br><span id="l3" class="tok"></span><br><span id="l4" class="tok"></span></div>"#;
        let (doc, laid) = layout_html(html, 300.0, 200.0);
        let xs: Vec<f32> = ["l0", "l1", "l2", "l3", "l4"]
            .iter()
            .map(|id| find_box_id(&doc, &laid, id).rect.x)
            .collect();
        // hypotenuse x = 100 - y: max x on [0,20]=100, [20,40]=80, [40,60]=60, [60,80]=40, [80,100]=20
        for (i, expected) in [100.0, 80.0, 60.0, 40.0, 20.0].into_iter().enumerate() {
            assert!(
                (xs[i] - expected).abs() < 1.0,
                "line {i} expected x={expected}, got {xs:?}"
            );
        }
    }

    #[test]
    fn shape_outside_polygon_right_float_trapezoid() {
        let html = r#"<!doctype html><style>
            * { margin: 0; padding: 0; }
            #wrap { width: 200px; font-size: 16px; line-height: 20px; text-align: right; }
            #f { float: right; width: 100px; height: 100px; shape-outside: polygon(100% 0, 100% 100%, 0 100%, 50% 0); }
            .tok { display: inline-block; vertical-align: top; width: 20px; height: 16px; }
        </style>
        <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span><br><span id="l1" class="tok"></span><br><span id="l2" class="tok"></span><br><span id="l3" class="tok"></span><br><span id="l4" class="tok"></span></div>"#;
        let (doc, laid) = layout_html(html, 200.0, 200.0);
        let rs: Vec<f32> = ["l0", "l1", "l2", "l3", "l4"]
            .iter()
            .map(|id| find_box_id(&doc, &laid, id).rect.right())
            .collect();
        // left edge of trapezoid runs from x=150 at y=0 to x=100 at y=100; right edges step down by 10px per band
        assert!(
            rs[0] > rs[1] && rs[1] > rs[2] && rs[2] > rs[3] && rs[3] > rs[4],
            "right edges must decrease: {rs:?}"
        );
        assert!(
            (rs[0] - 140.0).abs() < 1.0 && (rs[4] - 100.0).abs() < 1.0,
            "got {rs:?}"
        );
    }

    #[test]
    fn shape_outside_reference_boxes_margin_border_padding_content() {
        let make = |shape: &str| {
            let html = format!(
                r#"<style>
                    * {{ margin: 0; padding: 0; box-sizing: content-box; }}
                    #wrap {{ width: 300px; font-size: 16px; line-height: 20px; }}
                    #f {{ float: left; width: 40px; height: 40px; padding: 10px; border: 10px solid #000; margin: 10px; shape-outside: {shape}; }}
                    .tok {{ display: inline-block; width: 20px; height: 16px; }}
                </style>
                <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span><br><span id="l1" class="tok"></span><br><span id="l2" class="tok"></span></div>"#
            );
            let (doc, laid) = layout_html(&html, 300.0, 200.0);
            find_box_id(&doc, &laid, "l2").rect.x
        };
        // margin-box right=100, border-box right=90, padding-box right=80, content-box right=70
        let x_margin = make("margin-box");
        let x_border = make("border-box");
        let x_padding = make("padding-box");
        let x_content = make("content-box");
        assert!((x_margin - 100.0).abs() < 1.0, "margin-box={x_margin}");
        assert!((x_border - 90.0).abs() < 1.0, "border-box={x_border}");
        assert!((x_padding - 80.0).abs() < 1.0, "padding-box={x_padding}");
        assert!((x_content - 70.0).abs() < 1.0, "content-box={x_content}");
    }

    #[test]
    fn shape_margin_expands_shape_and_clamps_to_margin_box() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #wrap { width: 300px; font-size: 16px; line-height: 20px; }
            #f {
                float: left; width: 100px; height: 100px;
                shape-outside: inset(20px 40px 20px 0px);
                shape-margin: 15px;
            }
            .tok { display: inline-block; width: 20px; height: 16px; }
        </style>
        <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span><br><span id="l1" class="tok"></span><br><span id="l2" class="tok"></span></div>"#;
        let (doc, laid) = layout_html(html, 300.0, 200.0);
        // inset right edge is 60px, expanded by shape-margin 15px -> 75px at equator l2
        let x2 = find_box_id(&doc, &laid, "l2").rect.x;
        assert!((x2 - 75.0).abs() < 1.0, "expected 60 + 15 = 75, got {x2}");

        // giant shape-margin 80px must clamp to float's margin-box width 100px
        let clamped_html = html.replace("shape-margin: 15px;", "shape-margin: 80px;");
        let (doc2, laid2) = layout_html(&clamped_html, 300.0, 200.0);
        let x2_clamped = find_box_id(&doc2, &laid2, "l2").rect.x;
        assert!(
            (x2_clamped - 100.0).abs() < 1.0,
            "shape-margin must clamp to margin-box 100, got {x2_clamped}"
        );
    }

    #[test]
    fn shape_margin_percentage_resolves_against_containing_block_width() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #wrap { width: 400px; font-size: 16px; line-height: 20px; }
            #f {
                float: left; width: 100px; height: 100px;
                shape-outside: inset(0px 50px 0px 0px);
                shape-margin: 10%;
            }
            .tok { display: inline-block; width: 20px; height: 16px; }
        </style>
        <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span></div>"#;
        let (doc, laid) = layout_html(html, 400.0, 200.0);
        // 10% of 400px containing block = 40px -> 50 + 40 = 90px
        let x0 = find_box_id(&doc, &laid, "l0").rect.x;
        assert!(
            (x0 - 90.0).abs() < 1.0,
            "expected 50 + 10%*400 = 90, got {x0}"
        );
    }

    #[test]
    fn shape_outside_empty_shape_creates_no_float_area() {
        for shape in ["circle(0px)", "inset(50%)", "polygon(0 0, 100px 0, 50px 0)"] {
            let html = format!(
                r#"<style>
                    * {{ margin: 0; padding: 0; }}
                    #wrap {{ width: 240px; font-size: 16px; line-height: 20px; }}
                    #f {{ float: left; width: 100px; height: 100px; shape-outside: {shape}; shape-margin: 20px; }}
                    .tok {{ display: inline-block; width: 20px; height: 16px; }}
                </style>
                <div id="wrap"><div id="f"></div><span id="l0" class="tok"></span></div>"#
            );
            let (doc, laid) = layout_html(&html, 240.0, 160.0);
            let x0 = find_box_id(&doc, &laid, "l0").rect.x;
            assert!(
                x0 < 0.5,
                "empty shape {shape} must produce zero float exclusion, got x={x0}"
            );
        }
    }

    #[test]
    fn shape_outside_does_not_affect_float_to_float_or_clear() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #wrap { width: 300px; }
            #f1 { float: left; width: 100px; height: 80px; shape-outside: inset(0px 80px 0px 0px); }
            #f2 { float: left; width: 40px; height: 40px; }
            #clr { clear: left; height: 20px; }
        </style>
        <div id="wrap"><div id="f1"></div><div id="f2"></div><div id="clr"></div></div>"#;
        let (doc, laid) = layout_html(html, 300.0, 200.0);
        let f2 = find_box_id(&doc, &laid, "f2").rect;
        let clr = find_box_id(&doc, &laid, "clr").rect;
        assert!(
            (f2.x - 100.0).abs() < 0.5,
            "second float must sit beside margin-box at x=100, got {}",
            f2.x
        );
        assert!(
            (clr.y - 80.0).abs() < 0.5,
            "clear: left must sit below margin-box at y=80, got {}",
            clr.y
        );
    }

    #[test]
    fn shape_outside_wide_inline_steps_down_until_shape_narrows() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #wrap { width: 150px; font-size: 16px; line-height: 20px; }
            #f { float: left; width: 100px; height: 100px; shape-outside: polygon(0 0, 100px 0, 0 100px); }
            #wide { display: inline-block; width: 80px; height: 16px; }
        </style>
        <div id="wrap"><div id="f"></div><span id="wide"></span></div>"#;
        let (doc, laid) = layout_html(html, 150.0, 200.0);
        let wide = find_box_id(&doc, &laid, "wide").rect;
        // needs 80px in 150px container -> fits once polygon inset <= 70px (around y=40, before float bottom 100)
        assert!(
            wide.y >= 20.0 && wide.y < 80.0,
            "wide inline should step down along triangle, got y={}",
            wide.y
        );
    }
}

mod css_ruby_and_vertical_writing_polish {
    use super::*;

    #[derive(Debug)]
    struct RunSnap {
        x: f32,
        y: f32,
        width: f32,
        text: String,
        vertical: bool,
    }

    struct BoxSnap {
        rect: ceri_engine::Rect,
        text: Vec<RunSnap>,
    }

    fn find_box_id(doc: &Document, layout: &LayoutDocument, id: &str) -> Option<BoxSnap> {
        let node = doc.find_element_by_id(id)?;
        let mut stack = vec![&layout.root];
        while let Some(b) = stack.pop() {
            if b.node == node {
                return Some(BoxSnap {
                    rect: b.rect,
                    text: b
                        .text
                        .iter()
                        .map(|r| RunSnap {
                            x: r.x,
                            y: r.y,
                            width: r.width,
                            text: r.text.clone(),
                            vertical: r.writing_mode.is_vertical(),
                        })
                        .collect(),
                });
            }
            for child in b.children.iter().rev() {
                stack.push(child);
            }
        }
        None
    }

    fn layout_html(html: &str, width: f32, height: f32) -> (Document, LayoutDocument) {
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, Size { width, height });
        (doc, laid)
    }

    #[test]
    fn ruby_display_position_align_supports_and_ua_defaults() {
        assert_script_pass(
            r#"<ruby id="r">漢<rp id="p1">(</rp><rt id="t">かん</rt><rp id="p2">)</rp></ruby>
            <div id="out"></div>
            <script>
                const rcs = getComputedStyle(document.getElementById("r"));
                const tcs = getComputedStyle(document.getElementById("t"));
                const pcs = getComputedStyle(document.getElementById("p1"));
                const checks = [
                    CSS.supports("display", "ruby"),
                    CSS.supports("display", "ruby-base"),
                    CSS.supports("display", "ruby-text"),
                    CSS.supports("display", "ruby-base-container"),
                    CSS.supports("display", "ruby-text-container"),
                    CSS.supports("ruby-position", "over"),
                    CSS.supports("ruby-position", "under"),
                    CSS.supports("ruby-position", "alternate"),
                    CSS.supports("ruby-position", "alternate over"),
                    CSS.supports("ruby-position", "alternate under"),
                    CSS.supports("ruby-position", "inter-character"),
                    !CSS.supports("ruby-position", "sideways"),
                    CSS.supports("ruby-align", "start"),
                    CSS.supports("ruby-align", "center"),
                    CSS.supports("ruby-align", "space-between"),
                    CSS.supports("ruby-align", "space-around"),
                    !CSS.supports("ruby-align", "justify"),
                    rcs.display === "ruby",
                    pcs.display === "none",
                    parseFloat(tcs.fontSize) < parseFloat(rcs.fontSize)
                ];
                document.getElementById("out").textContent = checks.every(Boolean) ? "PASS" : JSON.stringify(checks);
            </script>"#,
        );
    }

    #[test]
    fn ruby_basic_over_places_rt_above_base_and_hides_rp() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { font-size: 20px; line-height: 24px; background: #ffffff; color: #000000; }
            rt { font-size: 10px; line-height: 12px; color: #cc0000; }
        </style>
        <p><ruby id="r"><rb id="b">Base</rb><rp id="rp1">(</rp><rt id="t">top</rt><rp id="rp2">)</rp></ruby></p>"#;
        let (doc, laid) = layout_html(html, 200.0, 100.0);
        let b = find_box_id(&doc, &laid, "b").expect("rb");
        let t = find_box_id(&doc, &laid, "t").expect("rt");
        assert!(
            find_box_id(&doc, &laid, "rp1").is_none(),
            "rp must be hidden"
        );
        assert!(
            find_box_id(&doc, &laid, "rp2").is_none(),
            "rp must be hidden"
        );
        assert!(
            t.rect.bottom() <= b.rect.y + 0.5,
            "over rt must sit above base: rt={:?} base={:?}",
            t.rect,
            b.rect
        );
        let canvas = laid.paint();
        let has_red = (0..canvas.height()).any(|y| {
            (0..canvas.width()).any(|x| {
                let p = pixel_at(&canvas, x, y);
                p[0] > 150 && p[1] < 60 && p[2] < 60
            })
        });
        assert!(
            has_red,
            "ruby annotation text should paint visible red pixels"
        );
    }

    #[test]
    fn ruby_position_under_places_rt_below_base() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { font-size: 20px; line-height: 24px; }
            ruby { ruby-position: under; }
            rt { font-size: 10px; line-height: 12px; }
        </style>
        <p><ruby id="r"><rb id="b">Base</rb><rt id="t">below</rt></ruby></p>"#;
        let (doc, laid) = layout_html(html, 200.0, 100.0);
        let b = find_box_id(&doc, &laid, "b").expect("rb");
        let t = find_box_id(&doc, &laid, "t").expect("rt");
        assert!(
            t.rect.y >= b.rect.bottom() - 0.5,
            "under rt must sit below base: rt={:?} base={:?}",
            t.rect,
            b.rect
        );
    }

    #[test]
    fn ruby_position_alternate_places_multi_tier_over_and_under() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { font-size: 20px; line-height: 24px; }
            #r1 { ruby-position: alternate over; }
            #r2 { ruby-position: alternate under; }
            rt { font-size: 10px; line-height: 12px; }
        </style>
        <p>
            <ruby id="r1"><rb id="b1">Base</rb><rt id="o1">one</rt><rtc><rt id="u1">two</rt></rtc></ruby>
            <ruby id="r2"><rb id="b2">Base</rb><rt id="u2">one</rt><rtc><rt id="o2">two</rt></rtc></ruby>
        </p>"#;
        let (doc, laid) = layout_html(html, 300.0, 120.0);
        let b1 = find_box_id(&doc, &laid, "b1").expect("b1");
        let o1 = find_box_id(&doc, &laid, "o1").expect("o1");
        let u1 = find_box_id(&doc, &laid, "u1").expect("u1");
        assert!(o1.rect.bottom() <= b1.rect.y + 0.5 && u1.rect.y >= b1.rect.bottom() - 0.5);

        let b2 = find_box_id(&doc, &laid, "b2").expect("b2");
        let u2 = find_box_id(&doc, &laid, "u2").expect("u2");
        let o2 = find_box_id(&doc, &laid, "o2").expect("o2");
        assert!(u2.rect.y >= b2.rect.bottom() - 0.5 && o2.rect.bottom() <= b2.rect.y + 0.5);
    }

    #[test]
    fn ruby_position_inter_character_places_rt_right_of_base() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { font-size: 20px; line-height: 24px; }
            ruby { ruby-position: inter-character; }
            rt { font-size: 10px; line-height: 12px; }
        </style>
        <p><ruby id="r"><rb id="b">Base</rb><rt id="t">ab</rt></ruby></p>"#;
        let (doc, laid) = layout_html(html, 200.0, 100.0);
        let b = find_box_id(&doc, &laid, "b").expect("rb");
        let t = find_box_id(&doc, &laid, "t").expect("rt");
        assert!(
            t.rect.x >= b.rect.right() - 0.5,
            "inter-character rt must sit right of base: rt={:?} base={:?}",
            t.rect,
            b.rect
        );
        assert!(t.text.iter().all(|run| run.vertical));
    }

    #[test]
    fn ruby_align_start_center_space_between_space_around() {
        let run_xs = |align: &str| {
            let html = format!(
                r#"<style>
                    * {{ margin: 0; padding: 0; }}
                    body {{ font-size: 20px; line-height: 24px; }}
                    ruby {{ ruby-align: {align}; }}
                    rt {{ font-size: 10px; line-height: 12px; }}
                </style>
                <p><ruby id="r"><rb id="b">WWWWWWWW</rb><rt id="t">ab</rt></ruby></p>"#
            );
            let (doc, laid) = layout_html(&html, 300.0, 100.0);
            let t = find_box_id(&doc, &laid, "t").expect("rt");
            let first_x = t.text.first().expect("first run").x - t.rect.x;
            let last_r = t
                .text
                .last()
                .map(|r| r.x + r.width - t.rect.x)
                .unwrap_or(0.0);
            (first_x, last_r, t.rect.width, t.text.len())
        };
        let (sx, _, sw, _) = run_xs("start");
        let (cx, cr, cw, _) = run_xs("center");
        let (bx, br, bw, bn) = run_xs("space-between");
        let (ax, ar, aw, an) = run_xs("space-around");
        assert!(sx < 0.5, "start must align flush left: {sx}");
        assert!(
            (cx - (cw - (cr - cx)) * 0.5).abs() < 1.5 && cx > 5.0,
            "center must center: cx={cx} cw={cw}"
        );
        assert!(
            bn == 2 && bx < 0.5 && (br - bw).abs() < 2.0,
            "space-between pins edges: bx={bx} br={br} bw={bw}"
        );
        assert!(
            an == 2 && ax > 2.0 && ax < cx && (aw - ar - ax).abs() < 2.0,
            "space-around has symmetric half-gaps: ax={ax} ar={ar} aw={aw}"
        );
        assert!(sw > 40.0);
    }

    #[test]
    fn ruby_align_start_respects_rtl_direction() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { font-size: 20px; line-height: 24px; direction: rtl; }
            ruby { ruby-align: start; }
            rt { font-size: 10px; line-height: 12px; }
        </style>
        <p><ruby id="r"><rb id="b">WWWWWWWW</rb><rt id="t">a</rt></ruby></p>"#;
        let (doc, laid) = layout_html(html, 300.0, 100.0);
        let t = find_box_id(&doc, &laid, "t").expect("rt");
        let run = t.text.first().expect("run");
        assert!(
            ((run.x + run.width) - t.rect.right()).abs() < 1.5,
            "rtl ruby-align: start must align flush right"
        );
    }

    #[test]
    fn ruby_inline_baseline_aligns_with_surrounding_text() {
        for pos in ["over", "under"] {
            let html = format!(
                r#"<style>
                    * {{ margin: 0; padding: 0; }}
                    p {{ font-size: 20px; line-height: 24px; }}
                    ruby {{ ruby-position: {pos}; }}
                    rt {{ font-size: 10px; line-height: 12px; }}
                </style>
                <p id="p">Before <ruby id="r"><rb id="b">Base</rb><rt id="t">note</rt></ruby> After</p>"#
            );
            let (doc, laid) = layout_html(&html, 300.0, 120.0);
            let p = find_box_id(&doc, &laid, "p").expect("p");
            let b = find_box_id(&doc, &laid, "b").expect("rb");
            let before_y = p
                .text
                .iter()
                .find(|r| r.text.contains("Before"))
                .expect("Before")
                .y;
            let base_y = b.text.first().expect("base run").y;
            assert!(
                (before_y - base_y).abs() < 3.0,
                "ruby-position: {pos} base y ({base_y}) must align with surrounding text y ({before_y})"
            );
        }
    }

    #[test]
    fn ruby_tabular_rb_rt_pairing_and_html_implicit_closing() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { font-size: 20px; line-height: 24px; }
            rt { font-size: 10px; line-height: 12px; }
        </style>
        <p><ruby id="r"><rb id="b1">AA<rb id="b2">BB<rt id="t1">11<rt id="t2">22</ruby></p>"#;
        let (doc, laid) = layout_html(html, 300.0, 100.0);
        let b1 = find_box_id(&doc, &laid, "b1").expect("b1");
        let b2 = find_box_id(&doc, &laid, "b2").expect("b2");
        let t1 = find_box_id(&doc, &laid, "t1").expect("t1");
        let t2 = find_box_id(&doc, &laid, "t2").expect("t2");
        assert!((t1.rect.x - b1.rect.x).abs() < 0.5 && (t2.rect.x - b2.rect.x).abs() < 0.5);
        assert!(
            b2.rect.x >= b1.rect.right() - 0.5,
            "second ruby pair must sit to the right of first"
        );
    }

    #[test]
    fn ruby_in_vertical_rl_and_vertical_lr_over_right_under_left() {
        for wm in ["vertical-rl", "vertical-lr"] {
            let html = format!(
                r#"<style>
                    * {{ margin: 0; padding: 0; }}
                    #box {{ writing-mode: {wm}; height: 200px; font-size: 20px; line-height: 24px; }}
                    #ro {{ ruby-position: over; ruby-align: start; }}
                    #ru {{ ruby-position: under; ruby-align: start; }}
                    rt {{ font-size: 10px; line-height: 12px; }}
                </style>
                <div id="box">
                    <ruby id="ro"><rb id="bo">AAA</rb><rt id="to">x</rt></ruby>
                    <ruby id="ru"><rb id="bu">BBB</rb><rt id="tu">y</rt></ruby>
                </div>"#
            );
            let (doc, laid) = layout_html(&html, 300.0, 220.0);
            let bo = find_box_id(&doc, &laid, "bo").expect("bo");
            let to = find_box_id(&doc, &laid, "to").expect("to");
            let bu = find_box_id(&doc, &laid, "bu").expect("bu");
            let tu = find_box_id(&doc, &laid, "tu").expect("tu");
            assert!(
                to.rect.x >= bo.rect.right() - 0.5,
                "{wm} over must sit right of base: to={:?} bo={:?}",
                to.rect,
                bo.rect
            );
            assert!(
                tu.rect.right() <= bu.rect.x + 0.5,
                "{wm} under must sit left of base: tu={:?} bu={:?}",
                tu.rect,
                bu.rect
            );
            assert!(
                (to.text[0].y - to.rect.y).abs() < 1.0,
                "{wm} ruby-align: start pins rt to top"
            );
        }
    }

    #[test]
    fn vertical_writing_auto_height_text_align_stays_inside_box() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #v {
                writing-mode: vertical-rl;
                text-align: center;
                font-size: 16px;
                line-height: 20px;
                white-space: pre-line;
            }
        </style>
        <div id="v">LongerLine
Hi</div>"#;
        let (doc, laid) = layout_html(html, 300.0, 500.0);
        let v = find_box_id(&doc, &laid, "v").expect("v");
        assert!(
            v.rect.height < 250.0,
            "auto-height vertical box should shrink to longest line, got {}",
            v.rect.height
        );
        for run in &v.text {
            assert!(
                run.y >= v.rect.y - 0.5 && run.y + run.width <= v.rect.bottom() + 1.0,
                "centered vertical run must remain inside auto-height box: run={:?} box={:?}",
                run,
                v.rect
            );
        }
        let hi = v.text.iter().find(|r| r.text == "Hi").expect("Hi");
        let long = v
            .text
            .iter()
            .find(|r| r.text == "LongerLine")
            .expect("LongerLine");
        assert!(
            hi.y > long.y + 5.0,
            "shorter line should be centered inside longest line height"
        );
    }

    #[test]
    fn vertical_writing_vertical_align_top_middle_bottom_cross_axis() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #rl { writing-mode: vertical-rl; height: 200px; line-height: 40px; }
            #lr { writing-mode: vertical-lr; height: 200px; line-height: 40px; }
            .s { display: inline-block; width: 10px; height: 20px; }
            .top { vertical-align: top; }
            .mid { vertical-align: middle; }
            .bot { vertical-align: bottom; }
        </style>
        <div id="rl"><span id="rl-top" class="s top"></span><span id="rl-mid" class="s mid"></span><span id="rl-bot" class="s bot"></span></div>
        <div id="lr"><span id="lr-top" class="s top"></span><span id="lr-mid" class="s mid"></span><span id="lr-bot" class="s bot"></span></div>"#;
        let (doc, laid) = layout_html(html, 300.0, 500.0);
        let rl_t = find_box_id(&doc, &laid, "rl-top").expect("rl-top").rect.x;
        let rl_m = find_box_id(&doc, &laid, "rl-mid").expect("rl-mid").rect.x;
        let rl_b = find_box_id(&doc, &laid, "rl-bot").expect("rl-bot").rect.x;
        assert!(
            rl_t > rl_m && rl_m > rl_b,
            "vertical-rl top (line-over) > middle > bottom (line-under): {rl_t} {rl_m} {rl_b}"
        );

        let lr_t = find_box_id(&doc, &laid, "lr-top").expect("lr-top").rect.x;
        let lr_m = find_box_id(&doc, &laid, "lr-mid").expect("lr-mid").rect.x;
        let lr_b = find_box_id(&doc, &laid, "lr-bot").expect("lr-bot").rect.x;
        assert!(
            lr_t > lr_m && lr_m > lr_b,
            "vertical-lr top (line-over) > middle > bottom (line-under): {lr_t} {lr_m} {lr_b}"
        );
    }

    #[test]
    fn vertical_writing_inline_padding_and_upright_decorations_paint() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #v { writing-mode: vertical-rl; text-orientation: upright; height: 200px; font-size: 16px; line-height: 24px; }
            #pad { padding-top: 20px; }
            #dec { text-decoration: underline overline line-through; text-decoration-color: #0000ff; }
        </style>
        <div id="v"><span id="pad">A</span><span id="dec">BB</span></div>"#;
        let (doc, laid) = layout_html(html, 120.0, 220.0);
        let v = find_box_id(&doc, &laid, "v").expect("v");
        let a = v.text.iter().find(|r| r.text == "A").expect("A");
        assert!(
            a.y >= 19.5,
            "padding-top on inline in vertical mode must shift inline start: y={}",
            a.y
        );

        let canvas = laid.paint();
        let dec = v.text.iter().find(|r| r.text == "BB").expect("BB");
        let sample_y = (dec.y + 8.0) as u32;
        let blue_xs: Vec<u32> = (0..canvas.width())
            .filter(|&x| {
                let p = pixel_at(&canvas, x, sample_y);
                p[2] > 200 && p[0] < 30 && p[1] < 30
            })
            .collect();
        assert!(
            blue_xs.len() >= 3 && blue_xs.last().unwrap() - blue_xs.first().unwrap() >= 10,
            "underline, line-through, and overline should paint at distinct vertical x coordinates: {blue_xs:?}"
        );
    }
}

mod css_masking_level_1 {
    use super::*;

    fn paint_html(html: &str, width: f32, height: f32) -> ceri_engine::Canvas {
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        layout(&doc, &sheet, Size { width, height }).paint()
    }

    #[test]
    fn mask_image_linear_and_radial_gradient_alpha_masking() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #lin { width: 80px; height: 40px; background: #ff0000; mask-image: linear-gradient(to right, #000 50%, transparent 50%); }
            #rad { width: 80px; height: 80px; background: #0000ff; mask-image: radial-gradient(circle at 40px 40px, #000 20px, transparent 21px); }
        </style>
        <div id="lin"></div><div id="rad"></div>"#;
        let canvas = paint_html(html, 100.0, 140.0);
        assert_eq!(&pixel_at(&canvas, 15, 20)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 65, 20)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 40, 80)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 5, 45)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_mode_luminance_vs_alpha_and_match_source() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            div { width: 80px; height: 24px; background: #ff0000; }
            #lum { mask-image: linear-gradient(to right, #ffffff 50%, #000000 50%); mask-mode: luminance; }
            #alp { mask-image: linear-gradient(to right, #ffffff 50%, #000000 50%); mask-mode: alpha; }
            #ms { mask-image: linear-gradient(to right, #ffffff 50%, #000000 50%); mask-mode: match-source; }
        </style>
        <div id="lum"></div><div id="alp"></div><div id="ms"></div>"#;
        let canvas = paint_html(html, 100.0, 90.0);
        // luminance keeps white half and hides black half
        assert_eq!(&pixel_at(&canvas, 15, 12)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 65, 12)[..3], &[255, 255, 255]);
        // alpha and match-source on css gradient keep both opaque halves
        assert_eq!(&pixel_at(&canvas, 65, 36)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 65, 60)[..3], &[255, 0, 0]);
    }

    #[test]
    fn mask_composite_add_subtract_intersect_and_exclude() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            div {
                width: 80px; height: 20px; background: #00aa00;
                mask-image:
                    linear-gradient(to right, #000 60px, transparent 60px),
                    linear-gradient(to right, transparent 20px, #000 20px);
            }
            #add { mask-composite: add; }
            #sub { mask-composite: subtract; }
            #int { mask-composite: intersect; }
            #exc { mask-composite: exclude; }
        </style>
        <div id="add"></div><div id="sub"></div><div id="int"></div><div id="exc"></div>"#;
        let canvas = paint_html(html, 100.0, 100.0);
        let green = [0, 170, 0];
        let white = [255, 255, 255];
        // add: union covers [0,80]
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &green);
        assert_eq!(&pixel_at(&canvas, 40, 10)[..3], &green);
        assert_eq!(&pixel_at(&canvas, 70, 10)[..3], &green);
        // subtract (source-out): top [0,60] minus bottom [20,80] = [0,20]
        assert_eq!(&pixel_at(&canvas, 10, 30)[..3], &green);
        assert_eq!(&pixel_at(&canvas, 40, 30)[..3], &white);
        assert_eq!(&pixel_at(&canvas, 70, 30)[..3], &white);
        // intersect (source-in): overlap [20,60]
        assert_eq!(&pixel_at(&canvas, 10, 50)[..3], &white);
        assert_eq!(&pixel_at(&canvas, 40, 50)[..3], &green);
        assert_eq!(&pixel_at(&canvas, 70, 50)[..3], &white);
        // exclude (xor): [0,20] U [60,80]
        assert_eq!(&pixel_at(&canvas, 10, 70)[..3], &green);
        assert_eq!(&pixel_at(&canvas, 40, 70)[..3], &white);
        assert_eq!(&pixel_at(&canvas, 70, 70)[..3], &green);
    }

    #[test]
    fn mask_composite_multi_layer_with_none_slot_and_bottom_layer() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            div { width: 60px; height: 20px; background: #ff0000; }
            #all-none { mask-image: none, none; }
            #int-none { mask-image: linear-gradient(#000, #000), none; mask-composite: intersect; }
            #add-none { mask-image: linear-gradient(#000, #000), none; mask-composite: add; }
        </style>
        <div id="all-none"></div><div id="int-none"></div><div id="add-none"></div>"#;
        let canvas = paint_html(html, 80.0, 80.0);
        // all-none disables masking so box paints normally
        assert_eq!(&pixel_at(&canvas, 30, 10)[..3], &[255, 0, 0]);
        // intersect with transparent none layer yields empty mask
        assert_eq!(&pixel_at(&canvas, 30, 30)[..3], &[255, 255, 255]);
        // add with transparent none layer keeps opaque top layer
        assert_eq!(&pixel_at(&canvas, 30, 50)[..3], &[255, 0, 0]);
    }

    #[test]
    fn mask_clip_border_padding_and_content_box() {
        let html = r#"<style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            .b {
                width: 80px; height: 40px;
                border: 8px solid #0000ff;
                padding: 8px;
                background: #ff0000;
                mask-image: linear-gradient(#000, #000);
            }
            #border { mask-clip: border-box; }
            #pad { mask-clip: padding-box; }
            #content { mask-clip: content-box; }
        </style>
        <div id="border" class="b"></div>
        <div id="pad" class="b"></div>
        <div id="content" class="b"></div>"#;
        let canvas = paint_html(html, 100.0, 140.0);
        // border-box shows border (x=4), padding (x=12), and content (x=40)
        assert_eq!(&pixel_at(&canvas, 4, 20)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 12, 20)[..3], &[255, 0, 0]);
        // padding-box clips border (x=4 white) but keeps padding (x=12 red)
        assert_eq!(&pixel_at(&canvas, 4, 60)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 12, 60)[..3], &[255, 0, 0]);
        // content-box clips border (x=4) and padding (x=12) while keeping content (x=40)
        assert_eq!(&pixel_at(&canvas, 4, 100)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 12, 100)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 40, 100)[..3], &[255, 0, 0]);
    }

    #[test]
    fn mask_clip_no_clip_preserves_overflowing_child_outside_border_box() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            .wrap {
                position: relative;
                width: 40px; height: 40px;
                background: #ff0000;
                mask-image: linear-gradient(#000, #000);
                mask-repeat: repeat;
            }
            #clipped { mask-clip: border-box; }
            #unclipped { margin-top: 10px; mask-clip: no-clip; }
            .child { position: absolute; left: 50px; top: 5px; width: 30px; height: 30px; background: #00aa00; }
        </style>
        <div id="clipped" class="wrap"><div class="child"></div></div>
        <div id="unclipped" class="wrap"><div class="child"></div></div>"#;
        let canvas = paint_html(html, 120.0, 120.0);
        // border-box clips the overflowing child at x=65
        assert_eq!(&pixel_at(&canvas, 65, 20)[..3], &[255, 255, 255]);
        // no-clip lets the repeating mask cover the overflowing child at x=65, y=70
        assert_eq!(&pixel_at(&canvas, 65, 70)[..3], &[0, 170, 0]);
    }

    #[test]
    fn mask_origin_content_padding_border_box_placement() {
        let html = r#"<style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            .b {
                width: 100px; height: 40px;
                border: 10px solid #0000ff;
                padding: 5px 15px;
                background: #ff0000;
                mask-image: linear-gradient(#000, #000);
                mask-size: 20px 40px;
                mask-repeat: no-repeat;
                mask-position: 0px 0px;
                mask-clip: border-box;
            }
            #o-border { mask-origin: border-box; }
            #o-pad { mask-origin: padding-box; }
            #o-content { mask-origin: content-box; }
        </style>
        <div id="o-border" class="b"></div>
        <div id="o-pad" class="b"></div>
        <div id="o-content" class="b"></div>"#;
        let canvas = paint_html(html, 120.0, 140.0);
        // border-box origin covers x=[0..20]: visible at x=5 (border), hidden at x=30
        assert_eq!(&pixel_at(&canvas, 5, 20)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 30, 20)[..3], &[255, 255, 255]);
        // padding-box origin covers x=[10..30]: hidden at x=5, visible at x=20
        assert_eq!(&pixel_at(&canvas, 5, 60)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 20, 60)[..3], &[255, 0, 0]);
        // content-box origin covers x=[25..45]: hidden at x=18, visible at x=35
        assert_eq!(&pixel_at(&canvas, 18, 100)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 35, 100)[..3], &[255, 0, 0]);
    }

    #[test]
    fn mask_position_size_and_repeat_longhands_and_tiling() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #tile {
                width: 80px; height: 40px; background: #0000ff;
                mask-image: linear-gradient(to right, #000 50%, transparent 50%);
                mask-size: 20px 20px;
                mask-repeat: repeat-x;
                mask-position: 0px 10px;
            }
        </style>
        <div id="tile"></div>"#;
        let canvas = paint_html(html, 100.0, 60.0);
        // top band y=4 is outside repeat-x strip y=[10..30]
        assert_eq!(&pixel_at(&canvas, 5, 4)[..3], &[255, 255, 255]);
        // inside y=20, stripes repeat every 20px: [0..10], [20..30], [40..50] visible
        assert_eq!(&pixel_at(&canvas, 5, 20)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 15, 20)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 25, 20)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 35, 20)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_shorthand_full_syntax_and_two_box_origin_clip_rule() {
        let html = r#"<style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            body { background: #ffffff; }
            #box {
                width: 100px; height: 50px;
                border: 10px solid #0000ff;
                padding: 10px;
                background: #ff0000;
                mask: linear-gradient(to right, #ffffff 50%, #000000 50%) 0px 0px / 40px 50px no-repeat content-box padding-box luminance;
            }
        </style>
        <div id="box"></div>"#;
        let canvas = paint_html(html, 120.0, 70.0);
        // origin is content-box (x=20), white half is 20px wide -> x=[20..40] visible
        assert_eq!(&pixel_at(&canvas, 5, 25)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 15, 25)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 30, 25)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 50, 25)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_shorthand_multi_layer_and_webkit_mask_aliases() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #multi {
                width: 80px; height: 24px; background: #ff0000;
                mask:
                    linear-gradient(to right, #000 60px, transparent 60px) exclude,
                    linear-gradient(to right, transparent 20px, #000 20px);
            }
            #wk {
                width: 80px; height: 24px; background: #0000ff;
                -webkit-mask-image:
                    linear-gradient(to right, #000 60px, transparent 60px),
                    linear-gradient(to right, transparent 20px, #000 20px);
                -webkit-mask-composite: source-in;
            }
        </style>
        <div id="multi"></div><div id="wk"></div>"#;
        let canvas = paint_html(html, 100.0, 70.0);
        // multi exclude keeps [0..20] and [60..80], hides [20..60]
        assert_eq!(&pixel_at(&canvas, 10, 12)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 40, 12)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 70, 12)[..3], &[255, 0, 0]);
        // webkit source-in == intersect keeps [20..60] only
        assert_eq!(&pixel_at(&canvas, 10, 36)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 40, 36)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 70, 36)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_image_url_data_svg_on_html_with_alpha_and_luminance() {
        let svg_url = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='60'%20height='30'%3E%3Crect%20x='0'%20y='0'%20width='30'%20height='30'%20fill='white'/%3E%3Crect%20x='30'%20y='0'%20width='30'%20height='30'%20fill='black'/%3E%3C/svg%3E";
        let html = format!(
            r#"<style>
            * {{ margin: 0; padding: 0; }}
            body {{ background: #ffffff; }}
            #a {{ width: 60px; height: 30px; background: #ff0000; mask-image: url("{svg_url}"); mask-mode: luminance; }}
            #b {{ width: 60px; height: 30px; background: #0000ff; mask-image: url("{svg_url}"); mask-mode: alpha; }}
        </style>
        <div id="a"></div><div id="b"></div>"#
        );
        let canvas = paint_html(&html, 80.0, 80.0);
        // luminance mode shows white left half and hides black right half
        assert_eq!(&pixel_at(&canvas, 15, 15)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 45, 15)[..3], &[255, 255, 255]);
        // alpha mode shows both opaque halves
        assert_eq!(&pixel_at(&canvas, 15, 45)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 45, 45)[..3], &[0, 0, 255]);
    }

    #[test]
    fn mask_image_svg_mask_element_on_html_luminance_and_mask_type_alpha() {
        let html = r##"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #m-lum { width: 80px; height: 30px; background: #ff0000; mask: url(#svg-lum); }
            #m-alp { width: 80px; height: 30px; background: #00aa00; mask: url(#svg-alp); }
        </style>
        <svg width="0" height="0" style="position:absolute">
            <defs>
                <mask id="svg-lum">
                    <rect x="0" y="0" width="40" height="30" fill="#ffffff" />
                    <rect x="40" y="0" width="40" height="30" fill="#000000" />
                </mask>
                <mask id="svg-alp" style="mask-type: alpha">
                    <rect x="0" y="0" width="40" height="30" fill="#000000" />
                </mask>
            </defs>
        </svg>
        <div id="m-lum"></div>
        <div id="m-alp"></div>"##;
        let canvas = paint_html(html, 100.0, 80.0);
        // default mask-type: luminance keeps white left half and hides black right half
        assert_eq!(&pixel_at(&canvas, 20, 15)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 60, 15)[..3], &[255, 255, 255]);
        // mask-type: alpha keeps opaque black left half and hides transparent right half
        assert_eq!(&pixel_at(&canvas, 20, 45)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 60, 45)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_image_svg_mask_element_on_html_with_mask_mode_override() {
        let html = r##"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #override-alpha { width: 80px; height: 30px; background: #0000ff; mask-image: url(#dark-mask); mask-mode: alpha; }
            #default-lum { width: 80px; height: 30px; background: #0000ff; mask-image: url(#dark-mask); mask-mode: match-source; }
        </style>
        <svg width="0" height="0" style="position:absolute">
            <defs>
                <mask id="dark-mask">
                    <rect x="0" y="0" width="40" height="30" fill="#000000" />
                </mask>
            </defs>
        </svg>
        <div id="override-alpha"></div>
        <div id="default-lum"></div>"##;
        let canvas = paint_html(html, 100.0, 80.0);
        // mask-mode: alpha overrides default svg luminance so opaque black rect reveals left half
        assert_eq!(&pixel_at(&canvas, 20, 15)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 60, 15)[..3], &[255, 255, 255]);
        // match-source uses luminance so black rect hides everything
        assert_eq!(&pixel_at(&canvas, 20, 45)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_image_svg_mask_element_object_bounding_box_and_user_space() {
        let html = r##"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #obb { width: 100px; height: 40px; background: #ff0000; mask-image: url(#obb-mask); }
        </style>
        <svg width="0" height="0" style="position:absolute">
            <defs>
                <mask id="obb-mask" maskContentUnits="objectBoundingBox">
                    <rect x="0.25" y="0" width="0.5" height="1" fill="#ffffff" />
                </mask>
            </defs>
        </svg>
        <div id="obb"></div>"##;
        let canvas = paint_html(html, 120.0, 60.0);
        // objectBoundingBox [0.25..0.75] of 100px => [25..75] visible
        assert_eq!(&pixel_at(&canvas, 10, 20)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 50, 20)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 90, 20)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_html_group_isolation_prevents_double_masking_overlapping_children() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #000000; }
            #parent {
                width: 60px; height: 60px;
                background: #ff0000;
                mask-image: linear-gradient(rgba(0, 0, 0, 0.5), rgba(0, 0, 0, 0.5));
            }
            #child { width: 60px; height: 60px; background: #0000ff; }
        </style>
        <div id="parent"><div id="child"></div></div>"#;
        let canvas = paint_html(html, 80.0, 80.0);
        let p = pixel_at(&canvas, 30, 30);
        // opaque blue child completely covers red parent inside the isolated group, then masked 50% over black -> ~(0, 0, 128)
        assert!(
            p[0] <= 2 && p[1] <= 2 && (124..=132).contains(&p[2]),
            "group isolation must mask flattened group once without red bleeding through: {p:?}"
        );
    }

    #[test]
    fn mask_on_svg_element_css_gradient_alpha_and_luminance() {
        let html = r##"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #r1 { mask-image: linear-gradient(to right, #000 50%, transparent 50%); }
            #r2 { mask-image: linear-gradient(to right, #ffffff 50%, #000000 50%); mask-mode: luminance; }
        </style>
        <svg width="100" height="80">
            <rect id="r1" x="10" y="5" width="80" height="30" fill="#ff0000" />
            <rect id="r2" x="10" y="45" width="80" height="30" fill="#00aa00" />
        </svg>"##;
        let canvas = paint_html(html, 120.0, 100.0);
        assert_eq!(&pixel_at(&canvas, 30, 20)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 70, 20)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 30, 60)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 70, 60)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_on_svg_element_multi_layer_composite_subtract_intersect_exclude() {
        let html = r##"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            rect {
                mask-image:
                    linear-gradient(to right, #000 60px, transparent 60px),
                    linear-gradient(to right, transparent 20px, #000 20px);
            }
            #s { mask-composite: subtract; }
            #i { mask-composite: intersect; }
            #e { mask-composite: exclude; }
        </style>
        <svg width="100" height="100">
            <rect id="s" x="0" y="0" width="80" height="25" fill="#ff0000" />
            <rect id="i" x="0" y="30" width="80" height="25" fill="#00aa00" />
            <rect id="e" x="0" y="60" width="80" height="25" fill="#0000ff" />
        </svg>"##;
        let canvas = paint_html(html, 100.0, 100.0);
        // subtract keeps [0..20]
        assert_eq!(&pixel_at(&canvas, 10, 12)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 40, 12)[..3], &[255, 255, 255]);
        // intersect keeps [20..60]
        assert_eq!(&pixel_at(&canvas, 10, 42)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 40, 42)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 70, 42)[..3], &[255, 255, 255]);
        // exclude keeps [0..20] and [60..80]
        assert_eq!(&pixel_at(&canvas, 10, 72)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 40, 72)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 70, 72)[..3], &[0, 0, 255]);
    }

    #[test]
    fn mask_on_svg_element_origin_and_clip_fill_stroke_view_box_and_no_clip() {
        let html = r##"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #fill-clip {
                mask-image: linear-gradient(#000, #000);
                mask-clip: fill-box;
            }
            #stroke-clip {
                mask-image: linear-gradient(#000, #000);
                mask-clip: stroke-box;
            }
            #view-origin {
                mask-image: linear-gradient(to right, #000 50px, transparent 50px);
                mask-origin: view-box;
                mask-clip: no-clip;
            }
        </style>
        <svg width="100" height="120">
            <rect id="fill-clip" x="20" y="10" width="40" height="20" fill="#ff0000" stroke="#0000ff" stroke-width="10" />
            <rect id="stroke-clip" x="20" y="50" width="40" height="20" fill="#ff0000" stroke="#0000ff" stroke-width="10" />
            <rect id="view-origin" x="30" y="90" width="40" height="20" fill="#00aa00" />
        </svg>"##;
        let canvas = paint_html(html, 120.0, 130.0);
        // fill-box clips the outer half of the 10px stroke at x=17 (outside [20..60])
        assert_eq!(&pixel_at(&canvas, 17, 20)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 40, 20)[..3], &[255, 0, 0]);
        // stroke-box keeps the outer stroke at x=17
        assert_eq!(&pixel_at(&canvas, 17, 60)[..3], &[0, 0, 255]);
        // view-box origin places 50px split at x=50 in viewport, cutting [30..70] in half
        assert_eq!(&pixel_at(&canvas, 40, 100)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 60, 100)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_on_svg_element_url_mask_with_mask_mode_override_and_data_url() {
        let data_svg = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='60'%20height='30'%3E%3Crect%20x='0'%20y='0'%20width='30'%20height='30'%20fill='black'/%3E%3C/svg%3E";
        let html = format!(
            r##"<style>
            * {{ margin: 0; padding: 0; }}
            body {{ background: #ffffff; }}
            #r-svg {{ mask: url(#m-dark); mask-mode: alpha; }}
            #r-data {{ mask-image: url("{data_svg}"); mask-mode: alpha; mask-repeat: no-repeat; }}
        </style>
        <svg width="100" height="80">
            <defs>
                <mask id="m-dark"><rect x="0" y="0" width="40" height="30" fill="#000000" /></mask>
            </defs>
            <rect id="r-svg" x="0" y="0" width="80" height="30" fill="#ff0000" />
            <rect id="r-data" x="0" y="40" width="60" height="30" fill="#0000ff" />
        </svg>"##
        );
        let canvas = paint_html(&html, 100.0, 90.0);
        // alpha override on black svg <mask> rect reveals left [0..40]
        assert_eq!(&pixel_at(&canvas, 20, 15)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 60, 15)[..3], &[255, 255, 255]);
        // data url svg mask reveals left [0..30]
        assert_eq!(&pixel_at(&canvas, 15, 55)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 45, 55)[..3], &[255, 255, 255]);
    }

    #[test]
    fn mask_at_supports_and_initial_inherit_reset_behavior() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #sup { width: 40px; height: 40px; background: #ff0000; }
            @supports (mask-mode: luminance) and (mask-composite: exclude) and (mask-clip: no-clip) and (mask-origin: view-box) {
                #sup { background: #00aa00; }
            }
            #reset {
                width: 40px; height: 40px; background: #0000ff;
                mask-image: linear-gradient(transparent, transparent);
                mask-image: initial;
            }
        </style>
        <div id="sup"></div><div id="reset"></div>"#;
        let canvas = paint_html(html, 60.0, 100.0);
        assert_eq!(&pixel_at(&canvas, 20, 20)[..3], &[0, 170, 0]);
        // mask-image: initial clears the transparent mask so blue box shows
        assert_eq!(&pixel_at(&canvas, 20, 60)[..3], &[0, 0, 255]);
    }
}

mod css_text_decoration_l4_and_emphasis {
    use super::*;

    fn paint_html(html: &str, width: f32, height: f32) -> ceri_engine::Canvas {
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        layout(&doc, &sheet, Size { width, height }).paint()
    }

    fn color_rows(
        canvas: &ceri_engine::Canvas,
        x_range: std::ops::Range<u32>,
        y_range: std::ops::Range<u32>,
        pred: impl Fn([u8; 4]) -> bool,
    ) -> Vec<u32> {
        let mut rows = Vec::new();
        for y in y_range {
            if x_range.clone().any(|x| pred(pixel_at(canvas, x, y))) {
                rows.push(y);
            }
        }
        rows
    }

    fn count_color_pixels(
        canvas: &ceri_engine::Canvas,
        x_range: std::ops::Range<u32>,
        y_range: std::ops::Range<u32>,
        pred: impl Fn([u8; 4]) -> bool,
    ) -> usize {
        let mut count = 0;
        for y in y_range {
            for x in x_range.clone() {
                if pred(pixel_at(canvas, x, y)) {
                    count += 1;
                }
            }
        }
        count
    }

    fn is_red(p: [u8; 4]) -> bool {
        p[0] > 200 && p[1] < 60 && p[2] < 60
    }

    fn is_blue(p: [u8; 4]) -> bool {
        p[2] > 200 && p[0] < 60 && p[1] < 60
    }

    fn is_green(p: [u8; 4]) -> bool {
        p[1] > 140 && p[0] < 60 && p[2] < 60
    }

    #[test]
    fn text_underline_offset_auto_zero_positive_negative_and_percentage() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 20px; line-height: 50px; }
            p { text-decoration: underline #ff0000; text-decoration-skip-ink: none; }
            #zero { text-underline-offset: 0px; }
            #pos { text-underline-offset: 8px; }
            #neg { text-underline-offset: -4px; }
            #pct { text-underline-offset: 50%; }
        </style>
        <p id="zero">aaaa</p>
        <p id="pos">aaaa</p>
        <p id="neg">aaaa</p>
        <p id="pct">aaaa</p>"#;
        let canvas = paint_html(html, 160.0, 220.0);
        let z_y = *color_rows(&canvas, 0..100, 0..50, is_red)
            .first()
            .expect("zero");
        let p_y = *color_rows(&canvas, 0..100, 50..100, is_red)
            .first()
            .expect("pos")
            - 50;
        let n_y = *color_rows(&canvas, 0..100, 100..150, is_red)
            .first()
            .expect("neg")
            - 100;
        let pct_y = *color_rows(&canvas, 0..100, 150..200, is_red)
            .first()
            .expect("pct")
            - 150;
        assert!(
            p_y >= z_y + 7 && p_y <= z_y + 9,
            "8px offset must shift down ~8px: zero={z_y} pos={p_y}"
        );
        assert!(
            n_y + 3 <= z_y && n_y + 5 >= z_y,
            "-4px offset must shift up ~4px: zero={z_y} neg={n_y}"
        );
        // 50% of 20px font-size == 10px
        assert!(
            pct_y >= z_y + 9 && pct_y <= z_y + 11,
            "50% offset must shift down ~10px: zero={z_y} pct={pct_y}"
        );
    }

    #[test]
    fn text_underline_offset_inherits_and_survives_text_decoration_shorthand() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 20px; line-height: 40px; }
            #ref { text-decoration: underline #ff0000; text-underline-offset: 0px; text-decoration-skip-ink: none; }
            #parent { text-underline-offset: 8px; text-decoration-skip-ink: none; }
            #child { text-decoration: underline #ff0000; }
        </style>
        <p id="ref">aaaa</p>
        <div id="parent"><span id="child">aaaa</span></div>"#;
        let canvas = paint_html(html, 160.0, 100.0);
        let r_y = *color_rows(&canvas, 0..100, 0..40, is_red)
            .first()
            .expect("ref");
        let c_y = *color_rows(&canvas, 0..100, 40..80, is_red)
            .first()
            .expect("child")
            - 40;
        assert!(
            c_y >= r_y + 7,
            "inherited text-underline-offset must not be reset by text-decoration shorthand: ref={r_y} child={c_y}"
        );
    }

    #[test]
    fn text_decoration_thickness_auto_from_font_length_percentage_and_zero() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 20px; line-height: 40px; }
            p { text-decoration: underline #ff0000; text-decoration-skip-ink: none; text-underline-offset: 4px; }
            #auto { text-decoration-thickness: auto; }
            #ff { text-decoration-thickness: from-font; }
            #px { text-decoration-thickness: 6px; }
            #pct { text-decoration-thickness: 25%; }
            #zero { text-decoration-thickness: 0px; }
        </style>
        <p id="auto">aaaa</p>
        <p id="ff">aaaa</p>
        <p id="px">aaaa</p>
        <p id="pct">aaaa</p>
        <p id="zero">aaaa</p>"#;
        let canvas = paint_html(html, 160.0, 220.0);
        let h_auto = color_rows(&canvas, 0..100, 0..40, is_red).len();
        let h_ff = color_rows(&canvas, 0..100, 40..80, is_red).len();
        let h_px = color_rows(&canvas, 0..100, 80..120, is_red).len();
        let h_pct = color_rows(&canvas, 0..100, 120..160, is_red).len();
        let h_zero = color_rows(&canvas, 0..100, 160..200, is_red).len();
        assert!(h_auto >= 1 && h_ff >= 1, "auto={h_auto} from-font={h_ff}");
        assert!((5..=7).contains(&h_px), "6px thickness rows={h_px}");
        // 25% of 20px == 5px
        assert!((4..=6).contains(&h_pct), "25% thickness rows={h_pct}");
        assert_eq!(h_zero, 0, "0px thickness must draw no underline");
    }

    #[test]
    fn text_decoration_thickness_in_shorthand_and_all_line_styles() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 20px; line-height: 44px; }
            #sh { text-decoration: underline solid #ff0000 5px; text-decoration-skip-ink: none; text-underline-offset: 4px; }
            #dbl { text-decoration: underline double #0000ff 3px; text-decoration-skip-ink: none; text-underline-offset: 4px; }
            #wavy { text-decoration: underline wavy #00aa00 2px; text-decoration-skip-ink: none; text-underline-offset: 4px; }
        </style>
        <p id="sh">aaaa</p>
        <p id="dbl">aaaa</p>
        <p id="wavy">aaaa</p>"#;
        let canvas = paint_html(html, 160.0, 150.0);
        let sh_rows = color_rows(&canvas, 0..100, 0..44, is_red);
        let dbl_rows = color_rows(&canvas, 0..100, 44..88, is_blue);
        let wavy_rows = color_rows(&canvas, 0..100, 88..132, is_green);
        assert!(sh_rows.len() >= 4, "shorthand 5px rows={sh_rows:?}");
        // double draws two 3px bars separated by a 3px gap
        assert!(
            dbl_rows.last().unwrap() - dbl_rows.first().unwrap() >= 7,
            "double 3px span={dbl_rows:?}"
        );
        assert!(wavy_rows.len() >= 3, "wavy 2px rows={wavy_rows:?}");
    }

    #[test]
    fn text_decoration_skip_ink_auto_and_all_skip_descenders_while_none_draws_through() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 24px; line-height: 44px; }
            p { text-decoration: underline #ff0000 2px; text-underline-offset: 2px; }
            #none { text-decoration-skip-ink: none; }
            #auto { text-decoration-skip-ink: auto; }
            #all { text-decoration-skip-ink: all; }
        </style>
        <p id="none">pgyqpgyq</p>
        <p id="auto">pgyqpgyq</p>
        <p id="all">pgyqpgyq</p>"#;
        let canvas = paint_html(html, 240.0, 150.0);
        let none_px = count_color_pixels(&canvas, 0..220, 0..44, is_red);
        let auto_px = count_color_pixels(&canvas, 0..220, 44..88, is_red);
        let all_px = count_color_pixels(&canvas, 0..220, 88..132, is_red);
        assert!(none_px > 40, "none should draw full underline: {none_px}");
        assert!(
            auto_px < none_px && all_px < none_px,
            "auto ({auto_px}) and all ({all_px}) must skip descender ink vs none ({none_px})"
        );
    }

    #[test]
    fn text_decoration_skip_ink_never_skips_line_through() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 24px; line-height: 44px; }
            p { text-decoration: line-through #ff0000 2px; }
            #none { text-decoration-skip-ink: none; }
            #all { text-decoration-skip-ink: all; }
        </style>
        <p id="none">MMMM</p>
        <p id="all">MMMM</p>"#;
        let canvas = paint_html(html, 180.0, 100.0);
        let none_px = count_color_pixels(&canvas, 0..160, 0..44, is_red);
        let all_px = count_color_pixels(&canvas, 0..160, 44..88, is_red);
        assert_eq!(
            none_px, all_px,
            "line-through must never skip ink: none={none_px} all={all_px}"
        );
        assert!(none_px > 20);
    }

    #[test]
    fn text_decoration_skip_ink_auto_continuous_on_cjk_vs_all_skips_cjk() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 24px; line-height: 44px; }
            p { text-decoration: underline #ff0000 2px; text-underline-offset: -12px; }
            #none { text-decoration-skip-ink: none; }
            #auto { text-decoration-skip-ink: auto; }
            #all { text-decoration-skip-ink: all; }
        </style>
        <p id="none">&#28450;&#23383;&#28450;&#23383;</p>
        <p id="auto">&#28450;&#23383;&#28450;&#23383;</p>
        <p id="all">&#28450;&#23383;&#28450;&#23383;</p>"#;
        let canvas = paint_html(html, 200.0, 150.0);
        let none_px = count_color_pixels(&canvas, 0..180, 0..44, is_red);
        let auto_px = count_color_pixels(&canvas, 0..180, 44..88, is_red);
        let all_px = count_color_pixels(&canvas, 0..180, 88..132, is_red);
        // auto keeps cjk underline continuous (matching none), while all skips intersecting cjk ink
        assert_eq!(
            auto_px, none_px,
            "auto should not skip cjk: auto={auto_px} none={none_px}"
        );
        assert!(
            all_px < auto_px,
            "all should skip intersecting cjk ink: all={all_px} auto={auto_px}"
        );
    }

    #[test]
    fn text_decoration_skip_ink_preserves_dashed_and_wavy_styles() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 24px; line-height: 44px; }
            #d-none { text-decoration: underline dashed #0000ff 2px; text-underline-offset: 2px; text-decoration-skip-ink: none; }
            #d-auto { text-decoration: underline dashed #0000ff 2px; text-underline-offset: 2px; text-decoration-skip-ink: auto; }
            #w-none { text-decoration: underline wavy #00aa00 2px; text-underline-offset: 2px; text-decoration-skip-ink: none; }
            #w-auto { text-decoration: underline wavy #00aa00 2px; text-underline-offset: 2px; text-decoration-skip-ink: auto; }
        </style>
        <p id="d-none">apagayap</p>
        <p id="d-auto">apagayap</p>
        <p id="w-none">apagayap</p>
        <p id="w-auto">apagayap</p>"#;
        let canvas = paint_html(html, 240.0, 200.0);
        let dn = count_color_pixels(&canvas, 0..220, 0..44, is_blue);
        let da = count_color_pixels(&canvas, 0..220, 44..88, is_blue);
        let wn = count_color_pixels(&canvas, 0..220, 88..132, is_green);
        let wa = count_color_pixels(&canvas, 0..220, 132..176, is_green);
        assert!(da > 0 && da < dn, "dashed skip-ink: auto={da} none={dn}");
        assert!(wa > 0 && wa < wn, "wavy skip-ink: auto={wa} none={wn}");
    }

    #[test]
    fn text_emphasis_style_filled_and_open_dot_circle_double_circle() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 24px; line-height: 50px; padding-top: 16px; }
            p { text-emphasis-color: #ff0000; }
            #dot { text-emphasis-style: filled dot; }
            #circ { text-emphasis-style: filled circle; }
            #open-circ { text-emphasis-style: open circle; }
            #dbl { text-emphasis-style: double-circle; }
        </style>
        <p id="dot">AA</p>
        <p id="circ">AA</p>
        <p id="open-circ">AA</p>
        <p id="dbl">AA</p>"#;
        let canvas = paint_html(html, 120.0, 240.0);
        let dot_px = count_color_pixels(&canvas, 0..100, 0..66, is_red);
        let circ_px = count_color_pixels(&canvas, 0..100, 66..116, is_red);
        let open_px = count_color_pixels(&canvas, 0..100, 116..166, is_red);
        let dbl_px = count_color_pixels(&canvas, 0..100, 166..216, is_red);
        assert!(
            dot_px > 0 && circ_px > dot_px,
            "filled circle ({circ_px}) > dot ({dot_px})"
        );
        assert!(
            open_px > 0 && open_px < circ_px,
            "open circle ({open_px}) < filled circle ({circ_px})"
        );
        assert!(
            dbl_px > open_px,
            "double-circle ({dbl_px}) > open circle ({open_px})"
        );
    }

    #[test]
    fn text_emphasis_style_triangle_and_sesame_filled_vs_open() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 24px; line-height: 50px; padding-top: 16px; }
            p { text-emphasis-color: #0000ff; }
            #ft { text-emphasis-style: filled triangle; }
            #ot { text-emphasis-style: open triangle; }
            #fs { text-emphasis-style: filled sesame; }
            #os { text-emphasis-style: open sesame; }
        </style>
        <p id="ft">AA</p>
        <p id="ot">AA</p>
        <p id="fs">AA</p>
        <p id="os">AA</p>"#;
        let canvas = paint_html(html, 120.0, 240.0);
        let ft = count_color_pixels(&canvas, 0..100, 0..66, is_blue);
        let ot = count_color_pixels(&canvas, 0..100, 66..116, is_blue);
        let fs = count_color_pixels(&canvas, 0..100, 116..166, is_blue);
        let os = count_color_pixels(&canvas, 0..100, 166..216, is_blue);
        assert!(
            ft > 10 && ot > 10 && fs > 10 && os > 10,
            "all shapes must paint: {ft} {ot} {fs} {os}"
        );
        assert_ne!(ft, ot, "filled and open triangle should differ");
        assert_ne!(fs, os, "filled and open sesame should differ");
    }

    #[test]
    fn text_emphasis_style_custom_string_and_first_grapheme_truncation() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 24px; line-height: 50px; padding-top: 16px; }
            #one { text-emphasis: "x" #ff0000; }
            #trunc { text-emphasis: "xyz" #ff0000; }
        </style>
        <p id="one">AA</p>
        <p id="trunc">AA</p>"#;
        let canvas = paint_html(html, 120.0, 130.0);
        let one_px = count_color_pixels(&canvas, 0..100, 0..66, is_red);
        let trunc_px = count_color_pixels(&canvas, 0..100, 66..116, is_red);
        assert!(one_px > 0, "custom string emphasis should paint");
        assert_eq!(
            one_px, trunc_px,
            "multi-char string must truncate to first grapheme cluster: one={one_px} trunc={trunc_px}"
        );
    }

    #[test]
    fn text_emphasis_color_explicit_and_currentcolor_and_shorthand_reset() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; font-size: 24px; line-height: 50px; padding-top: 16px; }
            #cur { color: #00aa00; text-emphasis-style: circle; text-emphasis-color: currentcolor; }
            #reset { color: #0000ff; text-emphasis-color: #ff0000; text-emphasis: circle; }
        </style>
        <p id="cur">A</p>
        <p id="reset">A</p>"#;
        let canvas = paint_html(html, 80.0, 140.0);
        // currentcolor draws green emphasis marks above the green glyph (y < 24)
        assert!(count_color_pixels(&canvas, 0..60, 0..24, is_green) > 0);
        // shorthand without color resets emphasis-color back to currentcolor (blue), not red
        assert_eq!(count_color_pixels(&canvas, 0..60, 50..120, is_red), 0);
        assert!(count_color_pixels(&canvas, 0..60, 50..85, is_blue) > 0);
    }

    #[test]
    fn text_emphasis_skips_whitespace_and_punctuation_but_marks_symbols() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 24px; line-height: 50px; padding-top: 16px; }
            p { text-emphasis: filled circle #ff0000; }
        </style>
        <p id="punc">.,! </p>
        <p id="sym">#%</p>"#;
        let canvas = paint_html(html, 120.0, 140.0);
        assert_eq!(
            count_color_pixels(&canvas, 0..100, 0..66, is_red),
            0,
            "punctuation and spaces must not receive emphasis marks"
        );
        assert!(
            count_color_pixels(&canvas, 0..100, 66..120, is_red) > 10,
            "# and % must receive emphasis marks"
        );
    }

    #[test]
    fn text_emphasis_position_over_vs_under_in_horizontal_writing_mode() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 20px; line-height: 50px; padding-top: 20px; }
            #over { text-emphasis: filled circle #ff0000; text-emphasis-position: over right; }
            #under { text-emphasis: filled circle #0000ff; text-emphasis-position: under left; }
        </style>
        <p id="over">AA</p>
        <p id="under">AA</p>"#;
        let canvas = paint_html(html, 100.0, 150.0);
        let over_rows = color_rows(&canvas, 0..80, 0..70, is_red);
        let under_rows = color_rows(&canvas, 0..80, 70..140, is_blue);
        assert!(!over_rows.is_empty() && !under_rows.is_empty());
        let over_rel = *over_rows.first().unwrap();
        let under_rel = *under_rows.first().unwrap() - 50;
        assert!(
            under_rel > over_rel + 18,
            "under mark ({under_rel}) must paint well below over mark ({over_rel})"
        );
    }

    #[test]
    fn text_emphasis_position_right_vs_left_in_vertical_rl_and_vertical_lr() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 20px; line-height: 28px; }
            .v { height: 100px; text-orientation: upright; margin-left: 30px; }
            #vr { writing-mode: vertical-rl; text-emphasis: filled circle #ff0000; text-emphasis-position: over right; }
            #vl { writing-mode: vertical-lr; text-emphasis: filled circle #0000ff; text-emphasis-position: over left; }
        </style>
        <div id="vr" class="v">AA</div>
        <div id="vl" class="v">AA</div>"#;
        let canvas = paint_html(html, 140.0, 220.0);
        let r_xs: Vec<u32> = (0..140)
            .filter(|&x| (0..100).any(|y| is_red(pixel_at(&canvas, x, y))))
            .collect();
        let l_xs: Vec<u32> = (0..140)
            .filter(|&x| (100..200).any(|y| is_blue(pixel_at(&canvas, x, y))))
            .collect();
        assert!(
            !r_xs.is_empty() && !l_xs.is_empty(),
            "r={r_xs:?} l={l_xs:?}"
        );
        // text column sits at x=[30..58]: right marks sit at x > 55, left marks sit at x < 32
        assert!(
            *r_xs.first().unwrap() > 54 && *l_xs.last().unwrap() < 32,
            "vertical right marks ({r_xs:?}) must be right of column and left marks ({l_xs:?}) left of column"
        );
    }

    #[test]
    fn text_emphasis_default_shape_circle_horizontal_vs_sesame_vertical() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 24px; line-height: 50px; }
            #h-def { padding-top: 16px; text-emphasis-style: filled; text-emphasis-color: #ff0000; }
            #h-cir { text-emphasis-style: filled circle; text-emphasis-color: #ff0000; }
            #v-def { writing-mode: vertical-rl; text-orientation: upright; height: 80px; margin-left: 20px; text-emphasis-style: filled; text-emphasis-color: #0000ff; }
            #v-ses { writing-mode: vertical-rl; text-orientation: upright; height: 80px; margin-left: 20px; text-emphasis-style: filled sesame; text-emphasis-color: #0000ff; }
        </style>
        <p id="h-def">A</p>
        <p id="h-cir">A</p>
        <div id="v-def">A</div>
        <div id="v-ses">A</div>"#;
        let canvas = paint_html(html, 120.0, 300.0);
        let h_def = count_color_pixels(&canvas, 0..80, 0..66, is_red);
        let h_cir = count_color_pixels(&canvas, 0..80, 66..116, is_red);
        let v_def = count_color_pixels(&canvas, 0..100, 116..196, is_blue);
        let v_ses = count_color_pixels(&canvas, 0..100, 196..276, is_blue);
        assert!(h_def > 10 && v_def > 10);
        assert_eq!(
            h_def, h_cir,
            "horizontal default shape must match filled circle"
        );
        assert_eq!(
            v_def, v_ses,
            "vertical default shape must match filled sesame"
        );
    }

    #[test]
    fn text_emphasis_with_ruby_same_side_places_marks_outside_ruby_annotation() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 20px; padding-top: 20px; }
            ruby { ruby-position: over; text-emphasis: filled circle #ff0000; text-emphasis-position: over right; }
            rt { color: #0000ff; }
        </style>
        <ruby>AA<rt>bb</rt></ruby>"#;
        let canvas = paint_html(html, 120.0, 100.0);
        let red_rows = color_rows(&canvas, 0..100, 0..90, is_red);
        let blue_rows = color_rows(&canvas, 0..100, 0..90, is_blue);
        assert!(
            !red_rows.is_empty() && !blue_rows.is_empty(),
            "red={red_rows:?} blue={blue_rows:?}"
        );
        // emphasis marks (red) must sit above ruby <rt> annotation (blue)
        assert!(
            *red_rows.last().unwrap() < *blue_rows.first().unwrap(),
            "same-side emphasis marks ({red_rows:?}) must sit outside/above ruby <rt> ({blue_rows:?})"
        );
    }

    #[test]
    fn text_emphasis_with_ruby_opposite_sides_places_ruby_over_and_marks_under() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 20px; padding-top: 20px; }
            ruby { ruby-position: over; text-emphasis: filled circle #ff0000; text-emphasis-position: under right; }
            rt { color: #0000ff; }
        </style>
        <ruby>AA<rt>bb</rt></ruby>"#;
        let canvas = paint_html(html, 120.0, 100.0);
        let red_rows = color_rows(&canvas, 0..100, 0..90, is_red);
        let blue_rows = color_rows(&canvas, 0..100, 0..90, is_blue);
        assert!(!red_rows.is_empty() && !blue_rows.is_empty());
        // ruby <rt> (blue) sits above base while emphasis marks (red) sit below base
        assert!(
            *blue_rows.last().unwrap() < *red_rows.first().unwrap(),
            "ruby over ({blue_rows:?}) and emphasis under ({red_rows:?}) must sit on opposite sides"
        );
    }

    #[test]
    fn text_emphasis_with_vertical_ruby_and_rt_ua_text_emphasis_none() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; color: #000000; font-size: 20px; }
            #wrap { writing-mode: vertical-rl; text-orientation: upright; height: 100px; margin-left: 20px; }
            ruby { ruby-position: over; text-emphasis: filled circle #ff0000; text-emphasis-position: over right; }
            rt { color: #0000ff; }
        </style>
        <div id="wrap"><ruby>AA<rt>bb</rt></ruby></div>"#;
        let canvas = paint_html(html, 140.0, 120.0);
        let red_xs: Vec<u32> = (0..140)
            .filter(|&x| (0..110).any(|y| is_red(pixel_at(&canvas, x, y))))
            .collect();
        let blue_xs: Vec<u32> = (0..140)
            .filter(|&x| (0..110).any(|y| is_blue(pixel_at(&canvas, x, y))))
            .collect();
        assert!(
            !red_xs.is_empty() && !blue_xs.is_empty(),
            "red={red_xs:?} blue={blue_xs:?}"
        );
        // in vertical-rl with ruby over (right) and emphasis right, emphasis sits outside/right of <rt>
        assert!(
            *red_xs.first().unwrap() > *blue_xs.last().unwrap(),
            "vertical ruby same-side emphasis ({red_xs:?}) must sit to the right of <rt> ({blue_xs:?})"
        );
    }

    #[test]
    fn text_decoration_l4_and_emphasis_at_supports_and_inheritance() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #sup { width: 40px; height: 40px; background: #ff0000; }
            @supports (text-underline-offset: 4px)
                and (text-decoration-thickness: from-font)
                and (text-decoration-skip-ink: auto)
                and (text-emphasis-style: open sesame)
                and (text-emphasis-color: red)
                and (text-emphasis-position: under left) {
                #sup { background: #00aa00; }
            }
            #inh-parent { color: #000000; font-size: 20px; line-height: 50px; padding-top: 16px; text-emphasis: filled circle #0000ff; }
            #inh-off { text-emphasis-style: none; }
        </style>
        <div id="sup"></div>
        <div id="inh-parent"><span id="inh-on">A</span><span id="inh-off">A</span></div>"#;
        let canvas = paint_html(html, 120.0, 130.0);
        assert_eq!(&pixel_at(&canvas, 20, 20)[..3], &[0, 170, 0]);
        // inherited emphasis paints blue marks on first A, none on second A
        assert!(count_color_pixels(&canvas, 0..18, 40..100, is_blue) > 0);
        assert_eq!(count_color_pixels(&canvas, 20..60, 40..100, is_blue), 0);
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn paint_html_doc(html: &str, width: f32, height: f32) -> Canvas {
    let doc = Document::parse(html).expect("doc");
    let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
    layout(&doc, &sheet, Size { width, height }).paint()
}

mod css_scroll_snap_and_overscroll {
    use super::*;

    #[cfg_attr(debug_assertions, inline(never))]
    fn host_scrolled(
        html: &str,
        viewport: Size,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    ) -> (EngineHost, ceri_engine::NodeId) {
        let mut host = open_host(html, viewport);
        host.input(InputEvent::Scroll {
            x,
            y,
            delta_x: dx,
            delta_y: dy,
        })
        .expect("scroll input");
        let scroller = {
            let doc = host.browser().document().expect("document");
            let doc = doc.borrow();
            doc.find_element_by_id("s").expect("#s")
        };
        (host, scroller)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn layout_scrolled(
        html: &str,
        w: f32,
        h: f32,
        id: &str,
        offset: (f32, f32),
    ) -> (Document, LayoutDocument, ceri_engine::NodeId) {
        let browser = open_browser(html);
        let node = {
            let doc = browser.document().expect("doc");
            let found = doc.borrow().find_element_by_id(id).expect("target element");
            let _ = &doc;
            found
        };
        let mut host = EngineHost::new(
            browser,
            Size {
                width: w,
                height: h,
            },
        );
        if offset != (0.0, 0.0) {
            // move via wheel delta from top so both layout and rescroll paths settle scroll snap
            host.input(InputEvent::Scroll {
                x: w * 0.5,
                y: h * 0.5,
                delta_x: offset.0,
                delta_y: offset.1,
            })
            .expect("scroll");
        }
        let laid = host
            .browser_mut()
            .layout(Size {
                width: w,
                height: h,
            })
            .expect("layout");
        let doc = host.browser().document().expect("doc").borrow().clone();
        let _ = render_frame(&mut host);
        (doc, (*laid).clone(), node)
    }

    #[test]
    fn scroll_snap_y_mandatory_snaps_to_nearest_start_center_end() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #s { width: 200px; height: 100px; overflow-y: auto; scrollbar-width: none; scroll-snap-type: y mandatory; }
            .card { width: 200px; height: 100px; }
            #c1 { background: #ff0000; scroll-snap-align: start; }
            #c2 { height: 60px; background: #00aa00; scroll-snap-align: center; }
            #c3 { background: #0000ff; scroll-snap-align: end; }
        </style>
        <div id="s"><div id="c1" class="card"></div><div id="c2" class="card"></div><div id="c3" class="card"></div></div>"#;
        let (mut host, s) = host_scrolled(
            html,
            Size {
                width: 240.0,
                height: 140.0,
            },
            50.0,
            50.0,
            0.0,
            75.0,
        );
        let layout_doc = host
            .browser_mut()
            .layout(Size {
                width: 240.0,
                height: 140.0,
            })
            .expect("layout");
        let off = layout_doc.scroll_offset(s).expect("scroller offset");
        // c2 sits at y=[100,160] with center 130; 100px snapport center 50 -> scroll y = 80
        assert!(
            (off.1 - 80.0).abs() < 1.0,
            "expected snap near center 80, got {off:?}"
        );
        let canvas = render_frame(&mut host);
        assert_eq!(&pixel_at(&canvas, 40, 50)[..3], &[0, 170, 0]);
    }

    #[test]
    fn scroll_snap_x_mandatory_and_horizontal_scrolling() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #s { width: 100px; height: 80px; overflow-x: auto; scrollbar-width: none; display: flex; scroll-snap-type: x mandatory; }
            .item { flex: 0 0 100px; width: 100px; height: 80px; scroll-snap-align: none start; }
        </style>
        <div id="s"><div class="item">a</div><div class="item">b</div><div class="item">c</div></div>"#;
        let (_doc, laid, s) = layout_scrolled(html, 120.0, 100.0, "s", (135.0, 0.0));
        let off = laid.scroll_offset(s).expect("offset");
        assert!(
            (off.0 - 100.0).abs() < 1.0,
            "expected horizontal snap at 100, got {off:?}"
        );
    }

    #[test]
    fn scroll_snap_block_and_inline_axes_follow_writing_mode_and_rtl() {
        let vertical_html = r#"<style>
            * { margin: 0; padding: 0; }
            #s { writing-mode: vertical-lr; width: 100px; height: 100px; overflow: auto; scrollbar-width: none; display: flex; flex-direction: column; scroll-snap-type: block mandatory; }
            .col { flex: 0 0 100px; width: 100px; height: 100px; scroll-snap-align: start none; }
        </style>
        <div id="s"><div class="col">1</div><div class="col">2</div><div class="col">3</div></div>"#;
        let (_doc, laid_v, s_v) = layout_scrolled(vertical_html, 120.0, 120.0, "s", (165.0, 0.0));
        let off_v = laid_v.scroll_offset(s_v).expect("vertical block snap");
        assert!(
            (off_v.0 - 200.0).abs() < 1.0,
            "vertical-lr block snaps horizontally to 200: {off_v:?}"
        );

        let rtl_html = r#"<style>
            * { margin: 0; padding: 0; }
            #s { direction: rtl; width: 100px; height: 80px; overflow-x: auto; scrollbar-width: none; scroll-snap-type: inline mandatory; }
            #track { display: flex; direction: rtl; width: 240px; height: 80px; }
            .card { flex: 0 0 80px; width: 80px; height: 80px; scroll-snap-align: none start; }
        </style>
        <div id="s"><div id="track"><div class="card">1</div><div class="card">2</div><div class="card">3</div></div></div>"#;
        let doc = Document::parse(rtl_html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid_r = layout(
            &doc,
            &sheet,
            Size {
                width: 120.0,
                height: 100.0,
            },
        );
        let s_r = doc.find_element_by_id("s").expect("#s");
        // the cards run leftward from the right edge, so card 2 starts one card along at x=-80
        let settled = laid_r
            .settle_scroll_delta(50.0, 40.0, -75.0, 0.0)
            .expect("settled");
        assert_eq!(settled.0, s_r);
        assert!(
            (settled.1.0 + 80.0).abs() < 1.0,
            "expected rtl inline snap x=-80, got {:?}",
            settled.1
        );
    }

    #[test]
    fn scroll_snap_both_2d_grid_snaps_nearest_point() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #s { width: 100px; height: 100px; overflow: auto; scroll-snap-type: both mandatory; }
            #grid { display: grid; grid-template-columns: 100px 100px; grid-template-rows: 100px 100px; width: 200px; height: 200px; }
            .cell { width: 100px; height: 100px; scroll-snap-align: start; }
        </style>
        <div id="s"><div id="grid"><div class="cell"></div><div class="cell"></div><div class="cell"></div><div class="cell"></div></div></div>"#;
        let (_doc, laid, s) = layout_scrolled(html, 120.0, 120.0, "s", (85.0, 90.0));
        let off = laid.scroll_offset(s).expect("2d snap offset");
        assert!(
            (off.0 - 100.0).abs() < 1.0 && (off.1 - 100.0).abs() < 1.0,
            "got {off:?}"
        );
    }

    #[test]
    fn scroll_snap_proximity_threshold_snaps_only_near_target() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #s { width: 200px; height: 120px; overflow-y: auto; scroll-snap-type: y proximity; }
            .row { width: 200px; height: 120px; scroll-snap-align: start; }
        </style>
        <div id="s"><div class="row"></div><div class="row"></div><div class="row"></div></div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(
            &doc,
            &sheet,
            Size {
                width: 220.0,
                height: 140.0,
            },
        );
        // threshold is snapport height / 3 = 40px: 60 is >40 from 0 and 120, so stays 60; 105 is <=40 from 120, so snaps to 120
        let far = laid
            .settle_scroll_delta(50.0, 50.0, 0.0, 60.0)
            .expect("far");
        assert!(
            (far.1.1 - 60.0).abs() < 1.0,
            "far proximity kept 60, got {:?}",
            far.1
        );
        let near = laid
            .settle_scroll_delta(50.0, 50.0, 0.0, 105.0)
            .expect("near");
        assert!(
            (near.1.1 - 120.0).abs() < 1.0,
            "near proximity snapped to 120, got {:?}",
            near.1
        );
    }

    #[test]
    fn scroll_snap_stop_always_vs_normal_on_directional_scroll() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #s { width: 200px; height: 100px; overflow-y: auto; scrollbar-width: none; scroll-snap-type: y mandatory; }
            .card { width: 200px; height: 100px; scroll-snap-align: start; }
            #stop { scroll-snap-stop: always; }
        </style>
        <div id="s"><div class="card"></div><div id="stop" class="card"></div><div class="card"></div><div class="card"></div></div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(
            &doc,
            &sheet,
            Size {
                width: 220.0,
                height: 120.0,
            },
        );
        // delta 280 from 0 passes #stop at y=100, so scroll-snap-stop: always stops at y=100
        let stopped = laid
            .settle_scroll_delta(50.0, 50.0, 0.0, 280.0)
            .expect("stop always");
        assert!(
            (stopped.1.1 - 100.0).abs() < 1.0,
            "must stop at always item 100, got {:?}",
            stopped.1
        );
        let (host, s) = host_scrolled(
            html,
            Size {
                width: 220.0,
                height: 120.0,
            },
            50.0,
            50.0,
            0.0,
            280.0,
        );
        drop(host);
        let _ = s;
    }

    #[test]
    fn scroll_padding_physical_logical_and_percentage_offsets_snapport() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #s { width: 200px; height: 100px; overflow-y: auto; scrollbar-width: none; scroll-snap-type: y mandatory; scroll-padding-block-start: 20%; }
            .card { width: 200px; height: 100px; scroll-snap-align: start; }
            #c2 { height: 60px; }
        </style>
        <div id="s"><div class="card"></div><div id="c2" class="card"></div><div class="card"></div></div>"#;
        let (_doc, laid, s) = layout_scrolled(html, 220.0, 120.0, "s", (0.0, 90.0));
        let off = laid.scroll_offset(s).expect("scroll padding offset");
        // card 2 top=100 minus 20% of 100px height (=20) -> scroll y = 80
        assert!(
            (off.1 - 80.0).abs() < 1.0,
            "expected 80 with 20% scroll-padding, got {off:?}"
        );
    }

    #[test]
    fn scroll_margin_physical_logical_and_negative_values() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #s { width: 200px; height: 100px; overflow-y: auto; scrollbar-width: none; scroll-snap-type: y mandatory; }
            .card { width: 200px; height: 100px; scroll-snap-align: start; }
            #c2 { scroll-margin-block-start: 15px; }
            #c3 { scroll-margin-top: -10px; }
        </style>
        <div id="s"><div class="card"></div><div id="c2" class="card"></div><div id="c3" class="card"></div></div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(
            &doc,
            &sheet,
            Size {
                width: 220.0,
                height: 120.0,
            },
        );
        // c2 top=100 with margin-top 15 -> area start=85
        let at_c2 = laid.settle_scroll_delta(50.0, 50.0, 0.0, 80.0).expect("c2");
        assert!(
            (at_c2.1.1 - 85.0).abs() < 1.0,
            "expected 85, got {:?}",
            at_c2.1
        );
        // c3 top=200 with margin-top -10 -> area start=210 (clamped to max_y=200)
        let at_c3 = laid
            .settle_scroll_delta(50.0, 50.0, 0.0, 195.0)
            .expect("c3");
        assert!(
            (at_c3.1.1 - 200.0).abs() < 1.0,
            "expected 200, got {:?}",
            at_c3.1
        );
    }

    #[test]
    fn overscroll_behavior_auto_chains_to_ancestor_scroller() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #outer { width: 200px; height: 200px; overflow-y: auto; }
            #inner { width: 180px; height: 100px; overflow-y: auto; overscroll-behavior: auto; }
            .fill { height: 220px; }
        </style>
        <div id="outer"><div id="inner"><div class="fill"></div></div><div class="fill"></div></div>"#;
        let mut host = open_host(
            html,
            Size {
                width: 240.0,
                height: 240.0,
            },
        );
        host.input(InputEvent::Scroll {
            x: 50.0,
            y: 50.0,
            delta_x: 0.0,
            delta_y: 120.0,
        })
        .expect("scroll inner to bottom");
        let outer = {
            let doc = host.browser().document().expect("doc");
            let doc = doc.borrow();
            doc.find_element_by_id("outer").expect("#outer")
        };
        let laid = host
            .browser_mut()
            .layout(Size {
                width: 240.0,
                height: 240.0,
            })
            .expect("layout");
        let chained = laid
            .settle_scroll_delta(50.0, 50.0, 0.0, 40.0)
            .expect("chained scroll");
        assert_eq!(chained.0, outer);
        assert!(
            (chained.1.1 - 40.0).abs() < 1.0,
            "outer must scroll +40, got {:?}",
            chained.1
        );
    }

    #[test]
    fn overscroll_behavior_contain_and_none_stop_scroll_chaining() {
        for mode in ["contain", "none"] {
            let html = format!(
                r#"<style>
                    * {{ margin: 0; padding: 0; }}
                    #outer {{ width: 200px; height: 200px; overflow-y: auto; }}
                    #inner {{ width: 180px; height: 100px; overflow-y: auto; overscroll-behavior: {mode}; }}
                    .fill {{ height: 220px; }}
                </style>
                <div id="outer"><div id="inner"><div class="fill"></div></div><div class="fill"></div></div>"#
            );
            let mut host = open_host(
                &html,
                Size {
                    width: 240.0,
                    height: 240.0,
                },
            );
            host.input(InputEvent::Scroll {
                x: 50.0,
                y: 50.0,
                delta_x: 0.0,
                delta_y: 120.0,
            })
            .expect("scroll inner to bottom");
            let laid = host
                .browser_mut()
                .layout(Size {
                    width: 240.0,
                    height: 240.0,
                })
                .expect("layout");
            assert!(
                laid.settle_scroll_delta(50.0, 50.0, 0.0, 40.0).is_none(),
                "overscroll-behavior: {mode} must block chaining to #outer"
            );
        }
    }

    #[test]
    fn overscroll_behavior_per_axis_and_logical_x_y_inline_block() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #outer { width: 120px; height: 120px; overflow: auto; }
            #wide { width: 400px; height: 400px; }
            #inner { width: 100px; height: 100px; overflow: auto; overscroll-behavior-block: contain; overscroll-behavior-inline: auto; }
            #content { width: 200px; height: 200px; }
        </style>
        <div id="outer"><div id="inner"><div id="content"></div></div><div id="wide"></div></div>"#;
        let mut host = open_host(
            html,
            Size {
                width: 200.0,
                height: 200.0,
            },
        );
        host.input(InputEvent::Scroll {
            x: 50.0,
            y: 50.0,
            delta_x: 120.0,
            delta_y: 120.0,
        })
        .expect("scroll inner to bottom-right");
        let outer = {
            let doc = host.browser().document().expect("doc");
            let doc = doc.borrow();
            doc.find_element_by_id("outer").expect("#outer")
        };
        let laid = host
            .browser_mut()
            .layout(Size {
                width: 200.0,
                height: 200.0,
            })
            .expect("layout");
        // diagonal scroll (30, 30): y is blocked by block:contain, x chains to #outer
        let res = laid
            .settle_scroll_delta(50.0, 50.0, 30.0, 30.0)
            .expect("horizontal chains");
        assert_eq!(res.0, outer);
        assert!(
            (res.1.0 - 30.0).abs() < 1.0 && res.1.1.abs() < 0.01,
            "expected (30,0), got {:?}",
            res.1
        );
    }

    #[test]
    fn overscroll_behavior_non_overflowing_auto_container_traps_scroll() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #outer { width: 200px; height: 200px; overflow-y: auto; }
            #inner { width: 180px; height: 100px; overflow: auto; overscroll-behavior: contain; }
            #small { height: 40px; }
            #tall { height: 400px; }
        </style>
        <div id="outer"><div id="inner"><div id="small"></div></div><div id="tall"></div></div>"#;
        let mut host = open_host(
            html,
            Size {
                width: 240.0,
                height: 240.0,
            },
        );
        host.input(InputEvent::Scroll {
            x: 50.0,
            y: 50.0,
            delta_x: 0.0,
            delta_y: 80.0,
        })
        .expect("scroll");
        let doc = host.browser().document().expect("doc");
        let outer = doc.borrow().find_element_by_id("outer").expect("#outer");
        drop(doc);
        let laid = host
            .browser_mut()
            .layout(Size {
                width: 240.0,
                height: 240.0,
            })
            .expect("layout");
        assert_eq!(laid.scroll_offset(outer), Some((0.0, 0.0)));
        assert!(laid.settle_scroll_delta(50.0, 50.0, 0.0, 80.0).is_none());
    }

    #[test]
    fn scroll_snap_shorthand_and_longhand_supports_and_rejection() {
        assert_script_pass(
            r#"<div id="out"></div>
            <script>
                const good = [
                    ["scroll-snap-type", "none"],
                    ["scroll-snap-type", "x mandatory"],
                    ["scroll-snap-type", "both proximity"],
                    ["scroll-snap-type", "block mandatory"],
                    ["scroll-snap-align", "center start"],
                    ["scroll-snap-stop", "always"],
                    ["scroll-padding", "10px 20% auto 4px"],
                    ["scroll-padding-inline-start", "12px"],
                    ["scroll-margin", "-10px 8px"],
                    ["scroll-margin-block-end", "4px"],
                    ["overscroll-behavior", "contain none"],
                    ["overscroll-behavior-inline", "contain"]
                ];
                const bad = [
                    ["scroll-snap-type", "mandatory"],
                    ["scroll-snap-type", "x y"],
                    ["scroll-snap-align", "start end center"],
                    ["scroll-snap-stop", "auto"],
                    ["scroll-padding-top", "-5px"],
                    ["scroll-margin-left", "10%"],
                    ["scroll-margin-left", "auto"],
                    ["overscroll-behavior", "auto contain none"]
                ];
                const fail = [];
                for (const [p, v] of good) if (!CSS.supports(p, v)) fail.push("+" + p + ":" + v);
                for (const [p, v] of bad) if (CSS.supports(p, v)) fail.push("-" + p + ":" + v);
                document.getElementById("out").textContent = fail.length ? fail.join(",") : "PASS";
            </script>"#,
        );
    }

    #[test]
    fn scroll_snap_nested_containers_isolate_descendant_snap_areas() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #outer { width: 200px; height: 100px; overflow-y: auto; scrollbar-width: none; scroll-snap-type: y mandatory; }
            #o1 { width: 200px; height: 100px; scroll-snap-align: start; }
            #inner { width: 150px; height: 100px; overflow-y: auto; scrollbar-width: none; }
            .sub { height: 60px; scroll-snap-align: start; }
            #o2 { height: 100px; scroll-snap-align: start; }
        </style>
        <div id="outer">
            <div id="o1"><div id="inner"><div class="sub"></div><div class="sub"></div></div></div>
            <div id="o2"></div>
        </div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let outer = doc.find_element_by_id("outer").expect("#outer");
        let laid = layout(
            &doc,
            &sheet,
            Size {
                width: 220.0,
                height: 120.0,
            },
        );
        // scrolling #outer outside #inner (190 > 150) snaps to #o2 at y=100, never .sub at y=60
        let res = laid
            .settle_scroll_delta(190.0, 50.0, 0.0, 65.0)
            .expect("outer snap");
        assert_eq!(res.0, outer);
        assert!(
            (res.1.1 - 100.0).abs() < 1.0,
            "expected #o2 snap 100, got {:?}",
            res.1
        );
    }
}

mod frame_windows {
    use super::*;

    #[test]
    fn srcdoc_paints_in_its_own_viewport_and_updates_after_dom_edits() {
        let mut host = open_host(
            r##"
            <style>
              body { margin: 0; background: #eeddcc }
              iframe { display: block; border: 3px solid #123456; width: 80px; height: 50px }
              div { background: black !important }
            </style>
            <iframe srcdoc="<style>html{overflow:hidden}body{margin:0}div{width:140px;height:40px;background:red}
              @media(max-width:90px){div{background:#008844}}</style><div></div>"></iframe>
        "##,
            VIEWPORT,
        );
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let frame = render_frame(&mut host);
        assert_eq!(pixel_at(&frame, 10, 10), [0, 136, 68, 255]);
        assert_eq!(pixel_at(&frame, 82, 10), [0, 136, 68, 255]);
        assert_eq!(pixel_at(&frame, 84, 10), [18, 52, 86, 255]);
        assert_eq!(pixel_at(&frame, 87, 10), [238, 221, 204, 255]);
        assert_eq!(pixel_at(&frame, 10, 48), [238, 221, 204, 255]);
        host.evaluate("document.querySelector('iframe').style.width = '100px'")
            .unwrap();
        let resized = render_frame(&mut host);
        assert_eq!(pixel_at(&resized, 10, 10), [255, 0, 0, 255]);
        host.evaluate(
            r##"
            const f = document.querySelector("iframe");
            f.contentDocument.querySelector("div").style.background = "#3344bb";
        "##,
        )
        .unwrap();
        let edited = render_frame(&mut host);
        assert_eq!(pixel_at(&edited, 10, 10), [51, 68, 187, 255]);
        host.evaluate("f.srcdoc = '<style>body{background:#ee11cc}</style>'")
            .unwrap();
        assert_eq!(
            pixel_at(&render_frame(&mut host), 10, 10),
            [51, 68, 187, 255]
        );
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let navigated = render_frame(&mut host);
        assert_eq!(pixel_at(&navigated, 10, 10), [238, 17, 204, 255]);
    }

    #[test]
    fn sandboxed_srcdoc_paints_without_exposing_its_document() {
        let mut host = open_host(
            r##"
            <style>body{margin:0}iframe{display:block;border:0}</style>
            <iframe sandbox srcdoc="<style>body{background:#8050c0}</style>"></iframe>
        "##,
            VIEWPORT,
        );
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let frame = render_frame(&mut host);
        assert_eq!(pixel_at(&frame, 16, 16), [128, 80, 192, 255]);
        assert!(host.evaluate("frames[0].frameElement").is_err());
        assert_eq!(
            host.evaluate("document.querySelector('iframe').contentDocument === null")
                .unwrap(),
            "true"
        );
    }

    #[test]
    fn blank_documents_paint_edits_and_respect_the_parent_style_policy() {
        let mut host = open_host("<iframe></iframe>", VIEWPORT);
        host.evaluate(
            r##"
            const doc = document.querySelector("iframe").contentDocument;
            doc.body.style.background = "#4080e0";
        "##,
        )
        .unwrap();
        assert_eq!(
            pixel_at(&render_frame(&mut host), 20, 20),
            [64, 128, 224, 255]
        );

        let mut restricted = open_host(
            r##"
            <meta http-equiv="Content-Security-Policy" content="style-src 'none'">
            <iframe srcdoc="<style>body{background:blue}</style><body style='background:red'>"></iframe>
        "##,
            VIEWPORT,
        );
        restricted.input(InputEvent::AdvanceTime(10)).unwrap();
        assert_eq!(
            pixel_at(&render_frame(&mut restricted), 20, 20),
            [255, 255, 255, 255]
        );
    }

    #[test]
    fn connected_frames_have_their_own_window_and_document() {
        let mut host = open_host(
            r#"<iframe name="child" srcdoc="<title>inside</title><p id='text'>child</p>"></iframe>"#,
            VIEWPORT,
        );
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let result = host.evaluate(r#"
            const f = document.querySelector('iframe');
            const w = f.contentWindow, d = f.contentDocument;
            const clone = document.createElement('iframe');
            const detached = clone.contentWindow === null && clone.contentDocument === null;
            document.body.append(clone);
            w.marker = 7;
            [w !== window, w === f.contentWindow, w === w.window, w.self === w,
             w.parent === window, w.top === window, w.frameElement === f,
             w.document === d, d.defaultView === w, d !== document,
             w === frames[0], frames.child === w, frames.length,
             d.title, d.getElementById('text').textContent, document.getElementById('text') === null,
             d.body.ownerDocument === d, d.body.isConnected, d.URL, w.location.href,
             w.crypto.getRandomValues(new Uint8Array(4)).length,
             detached, clone.contentDocument.URL, clone.contentWindow !== w,
             f.contentWindow.marker, typeof window.marker].join('|')
        "#).unwrap();
        assert_eq!(
            result,
            "true|true|true|true|true|true|true|true|true|true|true|true|2|inside|child|true|true|true|about:srcdoc|about:srcdoc|4|true|about:blank|true|7|undefined"
        );
    }

    #[test]
    fn changing_the_document_preserves_the_window_but_removal_discards_it() {
        let mut host = open_host("<div id='owner'></div>", VIEWPORT);
        let pending = host
            .evaluate(
                r#"
            const owner = document.getElementById('owner');
            const root = owner.attachShadow({mode:'open'});
            const frame = document.createElement('iframe');
            root.appendChild(frame);
            const first = frame.contentWindow;
            const blank = first.document;
            frame.srcdoc = '<body>second</body>';
            frame.contentDocument === blank
        "#,
            )
            .unwrap();
        assert_eq!(pending, "true");
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let result = host
            .evaluate(
                r#"
            const changed = first.document;
            const kept = first === frame.contentWindow && blank !== changed;
            owner.remove();
            const gone = !frame.contentWindow && !frame.contentDocument && first.closed;
            document.body.appendChild(owner);
            [kept, changed.body.textContent, blank.defaultView === null, gone,
             first.closed, frame.contentWindow !== first, frame.contentDocument !== changed,
             frame.contentDocument.defaultView === frame.contentWindow].join('|')
        "#,
            )
            .unwrap();
        assert_eq!(result, "true|second|true|true|true|true|true|true");
    }

    #[test]
    fn foreign_and_sandboxed_frames_protect_their_document() {
        let mut host = open_host(
            r#"<iframe src="https://other.invalid/"></iframe>
            <iframe sandbox srcdoc="<p>private</p>"></iframe>
            <iframe sandbox="allow-same-origin" srcdoc="<p>visible</p>"></iframe>"#,
            VIEWPORT,
        );
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let result = host.evaluate(r#"
            const all = document.querySelectorAll('iframe');
            function check(f) {
                const w = f.contentWindow;
                let denied = [];
                for (const key of ['document', 'crypto', 'frameElement']) {
                    try { w[key]; } catch(e) { denied.push(e.name); }
                }
                return [f.contentDocument === null, w === w.self, typeof w.postMessage, denied.join(',')].join(':');
            }
            [check(all[0]), check(all[1]), all[2].contentDocument.body.textContent].join('|')
        "#).unwrap();
        assert_eq!(
            result,
            "true:true:function:SecurityError,SecurityError,SecurityError|true:true:function:SecurityError,SecurityError,SecurityError|visible"
        );
    }

    #[test]
    fn messages_are_cloned_and_delivered_to_the_addressed_window_only() {
        let mut host = open_host("<iframe></iframe><iframe></iframe>", VIEWPORT);
        host.evaluate(r#"
            const child = document.querySelector('iframe').contentWindow;
            const received = [];
            child.addEventListener('message', function(e) {
                received.push([e.data.x,e.source===window,e.origin,e.target===child,e.currentTarget===child,this===child].join('/'));
            });
            window.addEventListener('message', () => received.push('wrong window'));
            const data = {x: 4};
            child.postMessage(data, location.origin);
            data.x = 9;
            child.postMessage(data, 'https://other.invalid');
        "#).unwrap();
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        assert_eq!(
            host.evaluate("received.join(',')").unwrap(),
            "4/true/https://app.ceri.invalid/true/true/true"
        );
    }

    #[test]
    fn a_frame_load_and_queued_messages_follow_the_active_document() {
        let mut host = open_host("<div></div>", VIEWPORT);
        host.evaluate(
            r#"
            const f = document.createElement('iframe');
            const seen = [];
            f.onload = () => seen.push('load:' + f.contentDocument.title);
            f.srcdoc = '<title>one</title>';
            document.body.appendChild(f);
            const w = f.contentWindow;
            w.onmessage = () => seen.push('stale');
            w.postMessage('first', '*');
            f.srcdoc = '<title>two</title>';
            w.onmessage = e => seen.push(e.data);
            w.postMessage('second', '*');
        "#,
        )
        .unwrap();
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        assert_eq!(
            host.evaluate("seen.join(',')").unwrap(),
            "first,second,load:two"
        );
        host.evaluate("w.onmessage = e => seen.push(e.data); w.postMessage('present', '*')")
            .unwrap();
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        host.evaluate(
            r#"
            w.postMessage('third', '*');
            f.remove();
            document.body.append(f);
        "#,
        )
        .unwrap();
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        assert_eq!(
            host.evaluate("seen.join(',')").unwrap(),
            "first,second,load:two,present,load:two"
        );
    }

    #[test]
    fn sandbox_changes_apply_only_to_the_next_frame_navigation() {
        let mut host = open_host("<iframe sandbox srcdoc='<p>one</p>'></iframe>", VIEWPORT);
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let pending = host
            .evaluate(
                r#"
            const f = document.querySelector('iframe');
            const w = f.contentWindow;
            f.removeAttribute('sandbox');
            f.src = 'https://other.invalid';
            const hidden = f.contentDocument === null;
            let blocked = false;
            try { w.document; } catch (e) { blocked = e.name === 'SecurityError'; }
            f.setAttribute('srcdoc', '<p>two</p>');
            f.contentDocument === null
        "#,
            )
            .unwrap();
        assert_eq!(pending, "true");
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let pending = host
            .evaluate(
                r#"
            const visible = w.document;
            f.setAttribute('sandbox', '');
            const same = f.contentDocument === visible;
            f.srcdoc = '<p>three</p>';
            f.contentDocument === visible
        "#,
            )
            .unwrap();
        assert_eq!(pending, "true");
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let result = host
            .evaluate(
                r#"
            [hidden, blocked, visible.body.textContent, same, w===f.contentWindow,
             f.contentDocument === null].join('|')
        "#,
            )
            .unwrap();
        assert_eq!(result, "true|true|two|true|true|true");
    }

    #[test]
    fn dynamic_frame_loads_do_not_depend_on_reading_content_window() {
        let mut host = open_host("<div></div>", VIEWPORT);
        host.evaluate(
            r#"
            const seen = [];
            const div = document.querySelector('div');
            div.innerHTML = '<iframe srcdoc="<p>first</p>"></iframe>';
            const f = div.firstElementChild;
            f.onload = () => seen.push(f.contentDocument.body.textContent);
            const next = document.createElement('iframe');
            next.srcdoc = '<p>second</p>';
            next.onload = () => seen.push(next.contentDocument.body.textContent);
            document.body.appendChild(next);
        "#,
        )
        .unwrap();
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        assert_eq!(host.evaluate("seen.join(',')").unwrap(), "first,second");
    }

    #[test]
    fn a_window_reference_rechecks_access_after_navigation() {
        let mut host = open_host("<iframe srcdoc='<p>one</p>'></iframe>", VIEWPORT);
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let pending = host
            .evaluate(
                r#"
            const f = document.querySelector('iframe');
            const w = f.contentWindow, oldDoc = w.document;
            w.fromFirst = true;
            f.removeAttribute('srcdoc');
            f.src = 'https://other.invalid';
            const same = w === f.contentWindow;
            let blocked = false;
            try { w.document; } catch (e) { blocked = e.name === 'SecurityError'; }
            const inaccessible = f.contentDocument === null && oldDoc.defaultView === null;
            f.srcdoc = '<p>new</p>';
            f.contentDocument === null
        "#,
            )
            .unwrap();
        assert_eq!(pending, "true");
        host.input(InputEvent::AdvanceTime(10)).unwrap();
        let result = host
            .evaluate(
                r#"
            [same,blocked,inaccessible,w===f.contentWindow,w.document.body.textContent,
              typeof w.fromFirst].join('|')
        "#,
            )
            .unwrap();
        assert_eq!(result, "true|true|true|true|new|undefined");
    }
}

mod css_light_dark_and_color_scheme {
    use super::*;
    use ceri_engine::{ColorScheme, UserPreferences};

    #[test]
    fn default_links_follow_the_used_scheme_without_overriding_author_colours() {
        let html = r#"<html><style>
            html { color-scheme: light dark }
            body { margin: 0; color: teal }
            a { display: block; width: 40px; height: 20px; background: currentColor }
        </style><body>
            <a href="next"></a>
            <a href="next" style="color-scheme: normal"></a>
            <a href="next" style="color-scheme: dark"></a>
            <a href="next" style="color: red"></a>
            <a href="next" style="color: inherit"></a>
            <a></a>
        </body></html>"#;
        let mut host = open_host(html, VIEWPORT);
        let light = [0, 0, 238];
        let dark = [158, 158, 255];
        let teal = [0, 128, 128];
        for (color_scheme, link) in [
            (ColorScheme::Light, light),
            (ColorScheme::Dark, dark),
            (ColorScheme::Light, light),
        ] {
            host.input(InputEvent::PreferencesChanged(Box::new(UserPreferences {
                color_scheme,
                ..UserPreferences::default()
            })))
            .unwrap();
            let frame = render_frame(&mut host);
            let expected = [link, light, dark, [255, 0, 0], teal, teal];
            for (row, color) in expected.iter().enumerate() {
                let pixel = pixel_at(&frame, 10, 10 + row as u32 * 20);
                assert_eq!(&pixel[..3], color, "{color_scheme:?} row {row}");
            }
        }
    }

    #[test]
    fn a_pressed_link_uses_the_active_colour_until_release() {
        let mut host = open_host(
            r#"<html style="color-scheme: dark"><body style="margin: 0">
            <a id="link" href="next" style="display: block; height: 40px">link</a>
            </body></html>"#,
            VIEWPORT,
        );
        let color = "getComputedStyle(document.getElementById('link')).color";
        let (x, y, button) = (10.0, 10.0, PointerButton::Primary);
        host.input(InputEvent::PointerDown { x, y, button })
            .unwrap();
        assert_eq!(host.evaluate(color).unwrap(), "rgb(255, 0, 0)");
        host.input(InputEvent::PointerUp { x, y, button }).unwrap();
        assert_eq!(host.evaluate(color).unwrap(), "rgb(158, 158, 255)");
    }

    #[test]
    fn default_text_tracks_the_root_scheme_across_preference_changes() {
        let html = r#"<html><style>
            html { color-scheme: light dark; background: light-dark(#eee, #222) }
            body { margin: 0 }
            p { margin: 0; width: 20px; height: 20px; background: currentColor }
        </style><p id="text"></p></html>"#;
        let mut host = open_host(html, VIEWPORT);
        for (color_scheme, text, canvas) in [
            (ColorScheme::Light, 0, 238),
            (ColorScheme::Dark, 255, 34),
            (ColorScheme::Light, 0, 238),
        ] {
            host.input(InputEvent::PreferencesChanged(Box::new(UserPreferences {
                color_scheme,
                ..UserPreferences::default()
            })))
            .unwrap();
            let frame = render_frame(&mut host);
            assert_eq!(&pixel_at(&frame, 30, 30)[..3], &[canvas; 3]);
            assert_eq!(&pixel_at(&frame, 10, 10)[..3], &[text; 3]);
            let computed = host
                .evaluate("getComputedStyle(document.getElementById('text')).color")
                .unwrap();
            assert_eq!(computed, format!("rgb({text}, {text}, {text})"));
        }
    }

    #[test]
    fn the_default_canvas_and_text_switch_together_only_for_opted_in_pages() {
        let html = r#"<html><body style="margin: 0">
            <div style="width: 20px; height: 20px; background: currentColor"></div>
            </body></html>"#;
        let mut host = open_host(html, VIEWPORT);
        host.input(InputEvent::PreferencesChanged(Box::new(UserPreferences {
            color_scheme: ColorScheme::Dark,
            ..UserPreferences::default()
        })))
        .unwrap();
        for (style, text, canvas) in [
            ("", 0, 255),
            ("color-scheme: dark", 255, 18),
            ("color-scheme: dark; color: black", 0, 18),
            ("all: initial; color-scheme: dark; display: block", 255, 18),
            ("color-scheme: light", 0, 255),
        ] {
            host.evaluate(&format!(
                "document.documentElement.style.cssText = '{style}'"
            ))
            .unwrap();
            let frame = render_frame(&mut host);
            assert_eq!(&pixel_at(&frame, 10, 10)[..3], &[text; 3], "{style}");
            assert_eq!(&pixel_at(&frame, 30, 30)[..3], &[canvas; 3], "{style}");
        }
    }

    #[test]
    fn canvas_text_is_initial_but_children_inherit_the_computed_color() {
        assert_script_pass(
            r#"<html><head><meta name="color-scheme" content="dark"></head>
            <body><p id="child" style="color-scheme: light"></p><output id="out"></output>
            <script>
              const root = document.documentElement;
              const child = document.getElementById("child");
              const read = () => getComputedStyle(child).color;
              const results = [read()];
              child.style.color = "initial";
              results.push(read());
              child.style.color = "inherit";
              root.style.color = "red";
              results.push(read());
              root.style.color = "initial";
              results.push(read());
              root.style.colorScheme = "light";
              results.push(read());
              const white = "rgb(255, 255, 255)", black = "rgb(0, 0, 0)";
              const expected = [white, black, "rgb(255, 0, 0)", white, black];
              document.getElementById("out").textContent =
                results.join() === expected.join() ? "PASS" : results.join(" / ");
            </script></body></html>"#,
        );
    }

    #[test]
    fn light_dark_follows_user_preference_with_light_dark_scheme() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            :root { color-scheme: light dark; }
            #box { width: 60px; height: 60px; background-color: light-dark(#ff0000, #00aa00); }
        </style><div id="box"></div>"#;
        let mut host = open_host(
            html,
            Size {
                width: 80.0,
                height: 80.0,
            },
        );
        let light = render_frame(&mut host);
        assert_eq!(&pixel_at(&light, 20, 20)[..3], &[255, 0, 0]);
        host.input(InputEvent::PreferencesChanged(Box::new(UserPreferences {
            color_scheme: ColorScheme::Dark,
            ..UserPreferences::default()
        })))
        .expect("prefs dark");
        let dark = render_frame(&mut host);
        assert_eq!(&pixel_at(&dark, 20, 20)[..3], &[0, 170, 0]);
        host.input(InputEvent::PreferencesChanged(Box::new(UserPreferences {
            color_scheme: ColorScheme::Light,
            ..UserPreferences::default()
        })))
        .expect("prefs light");
        let back = render_frame(&mut host);
        assert_eq!(&pixel_at(&back, 20, 20)[..3], &[255, 0, 0]);
    }

    #[test]
    fn color_scheme_forces_light_or_dark_regardless_of_host_preference() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #d { width: 40px; height: 40px; color-scheme: dark; background-color: light-dark(#ff0000, #00aa00); }
            #l { width: 40px; height: 40px; color-scheme: light; background-color: light-dark(#ff0000, #00aa00); }
            #n { width: 40px; height: 40px; color-scheme: normal; background-color: light-dark(#ff0000, #00aa00); }
        </style><div id="d"></div><div id="l"></div><div id="n"></div>"#;
        let mut browser = open_browser(html);
        browser.set_user_preferences(UserPreferences {
            color_scheme: ColorScheme::Dark,
            ..UserPreferences::default()
        });
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 60.0,
                height: 140.0,
            },
        );
        let canvas = render_frame(&mut host);
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 10, 50)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 10, 90)[..3], &[255, 0, 0]);
    }

    #[test]
    fn color_scheme_inherits_and_overrides_in_subtrees() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #p { color-scheme: dark; }
            #child { width: 40px; height: 40px; background: light-dark(#ff0000, #00aa00); }
            #reset { color-scheme: light; width: 40px; height: 40px; background: light-dark(#ff0000, #00aa00); }
        </style><div id="p"><div id="child"></div><div id="reset"></div></div>"#;
        let canvas = paint_html_doc(html, 60.0, 100.0);
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 10, 50)[..3], &[255, 0, 0]);
    }

    #[test]
    fn light_dark_works_regardless_of_declaration_order_and_with_var() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #a { --bg: light-dark(#ff0000, #0000ff); background: var(--bg); color-scheme: dark; width: 40px; height: 40px; }
            #b { color: light-dark(#ff0000, #00aa00); color-scheme: dark; background: currentColor; width: 40px; height: 40px; }
        </style><div id="a"></div><div id="b"></div>"#;
        let canvas = paint_html_doc(html, 60.0, 100.0);
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 10, 50)[..3], &[0, 170, 0]);
    }

    #[test]
    fn meta_color_scheme_sets_root_default_and_css_overrides() {
        let meta_dark = r#"<head><meta name="color-scheme" content="dark"></head>
            <style>* { margin: 0; } #box { width: 40px; height: 40px; background: light-dark(#ff0000, #00aa00); }</style>
            <div id="box"></div>"#;
        let c1 = paint_html_doc(meta_dark, 60.0, 60.0);
        assert_eq!(&pixel_at(&c1, 10, 10)[..3], &[0, 170, 0]);

        let css_override = r#"<head><meta name="color-scheme" content="dark"></head>
            <style>* { margin: 0; } :root { color-scheme: light; } #box { width: 40px; height: 40px; background: light-dark(#ff0000, #00aa00); }</style>
            <div id="box"></div>"#;
        let c2 = paint_html_doc(css_override, 60.0, 60.0);
        assert_eq!(&pixel_at(&c2, 10, 10)[..3], &[255, 0, 0]);
    }

    #[test]
    fn color_scheme_only_keyword_parsing_and_mixed_schemes() {
        assert_script_pass(
            r#"<div id="out"></div>
            <script>
                const ok = ["normal", "light", "dark", "light dark", "only light", "only dark", "light only", "dark light only", "custom-theme"];
                const bad = ["only", "light only dark", "only only light", "normal light", "none", "10px"];
                const fail = [];
                for (const v of ok) if (!CSS.supports("color-scheme", v)) fail.push("+" + v);
                for (const v of bad) if (CSS.supports("color-scheme", v)) fail.push("-" + v);
                document.getElementById("out").textContent = fail.length ? fail.join(",") : "PASS";
            </script>"#,
        );
    }

    #[test]
    fn light_dark_inside_gradients_color_mix_shadows_and_currentcolor() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #wrap { color-scheme: dark; }
            #mix { width: 40px; height: 40px; background: color-mix(in srgb, light-dark(#ff0000, #00ff00) 50%, #0000ff); }
            #grad { width: 40px; height: 40px; background-image: linear-gradient(to right, light-dark(#ff0000, #00aa00), light-dark(#ff0000, #00aa00)); }
            #sh { width: 20px; height: 20px; background: #ffffff; box-shadow: 25px 0 0 0 light-dark(#ff0000, #0000ff); }
        </style><div id="wrap"><div id="mix"></div><div id="grad"></div><div id="sh"></div></div>"#;
        let canvas = paint_html_doc(html, 80.0, 120.0);
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[0, 128, 128]);
        assert_eq!(&pixel_at(&canvas, 10, 50)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 30, 90)[..3], &[0, 0, 255]);
    }

    #[test]
    fn color_scheme_switches_system_colors_canvas_and_canvastext() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #l { color-scheme: light; width: 40px; height: 40px; background: Canvas; }
            #d { color-scheme: dark; width: 40px; height: 40px; background: Canvas; }
            #c { color-scheme: dark; width: 40px; height: 40px; background: light-dark(black, CanvasText); }
        </style><div id="l"></div><div id="d"></div><div id="c"></div>"#;
        let canvas = paint_html_doc(html, 60.0, 140.0);
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[255, 255, 255]);
        assert_eq!(&pixel_at(&canvas, 10, 50)[..3], &[18, 18, 18]);
        assert_eq!(&pixel_at(&canvas, 10, 90)[..3], &[255, 255, 255]);
    }

    #[test]
    fn light_dark_at_supports_and_invalid_arg_fallback() {
        assert_script_pass(
            r#"<style>#t { color: rgb(0, 128, 0); color: light-dark(red, invalid_color); }</style>
            <div id="t"></div><div id="out"></div>
            <script>
                const ok = CSS.supports("color", "light-dark(red, blue)")
                    && CSS.supports("background-color", "light-dark(#fff, oklch(0.5 0.2 120))")
                    && !CSS.supports("color", "light-dark(red)")
                    && !CSS.supports("color", "light-dark(red, 10px)")
                    && !CSS.supports("color", "light-dark(red, green, blue)");
                const c = getComputedStyle(document.getElementById("t")).color;
                document.getElementById("out").textContent = (ok && c === "rgb(0, 128, 0)") ? "PASS" : ("FAIL:" + ok + ":" + c);
            </script>"#,
        );
    }
}

mod css_image_set {
    use super::*;

    fn svg_box(color: &str, w: u32, h: u32) -> Vec<u8> {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}'><rect width='{w}' height='{h}' fill='{color}'/></svg>"
        )
        .into_bytes()
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn host_with_images(html: &str, scale: f32, viewport: Size) -> EngineHost {
        let mut resources = bundle(html);
        resources
            .insert("/1x.svg", "image/svg+xml", svg_box("#ff0000", 40, 40))
            .expect("1x svg");
        resources
            .insert("/2x.svg", "image/svg+xml", svg_box("#00aa00", 40, 40))
            .expect("2x svg");
        resources
            .insert("/3x.svg", "image/svg+xml", svg_box("#0000ff", 40, 40))
            .expect("3x svg");
        resources
            .insert("/big2x.svg", "image/svg+xml", svg_box("#00ff00", 20, 20))
            .expect("big 2x svg");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("navigate");
        EngineHost::with_scale(browser, viewport, scale)
    }

    #[test]
    fn image_set_selects_1x_at_dpr1_and_2x_at_dpr2_and_live_scale_change() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #box { width: 40px; height: 40px; background-image: image-set(url("/1x.svg") 1x, url("/2x.svg") 2x); }
        </style><div id="box"></div>"#;
        let mut host = host_with_images(
            html,
            1.0,
            Size {
                width: 60.0,
                height: 60.0,
            },
        );
        let c1 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c1, 20, 20)[..3], &[255, 0, 0]);
        host.input(InputEvent::ScaleChanged(2.0)).expect("scale 2x");
        let c2 = render_frame(&mut host);
        assert_eq!(&pixel_at(&c2, 40, 40)[..3], &[0, 170, 0]);
    }

    #[test]
    fn image_set_selects_least_greater_at_fractional_dpr_and_highest_below() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #box { width: 40px; height: 40px; background-image: image-set(url("/1x.svg") 1x, url("/2x.svg") 2x); }
        </style><div id="box"></div>"#;
        let mut h15 = host_with_images(
            html,
            1.5,
            Size {
                width: 60.0,
                height: 60.0,
            },
        );
        let c15 = render_frame(&mut h15);
        assert_eq!(&pixel_at(&c15, 30, 30)[..3], &[0, 170, 0]);

        let mut h30 = host_with_images(
            html,
            3.0,
            Size {
                width: 60.0,
                height: 60.0,
            },
        );
        let c30 = render_frame(&mut h30);
        assert_eq!(&pixel_at(&c30, 60, 60)[..3], &[0, 170, 0]);
    }

    #[test]
    fn image_set_units_dppx_dpi_dpcm_and_omitted_default_1x() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #a { width: 20px; height: 20px; background-image: image-set(url("/1x.svg"), url("/2x.svg") 192dpi); }
            #b { width: 20px; height: 20px; background-image: image-set(url("/1x.svg") 1dppx, url("/3x.svg") 113.3858dpcm); }
        </style><div id="a"></div><div id="b"></div>"#;
        let mut host = host_with_images(
            html,
            2.0,
            Size {
                width: 40.0,
                height: 60.0,
            },
        );
        let c = render_frame(&mut host);
        assert_eq!(&pixel_at(&c, 20, 20)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&c, 20, 60)[..3], &[0, 0, 255]);
    }

    #[test]
    fn image_set_string_url_syntax_and_webkit_alias_and_gradients() {
        let mut resources = bundle(
            r#"<link rel="stylesheet" href="/css/theme.css">
            <style>* { margin: 0; padding: 0; } #g { width: 30px; height: 30px; background-image: -webkit-image-set(linear-gradient(#ff0000, #ff0000) 1x, linear-gradient(#0000ff, #0000ff) 2x); }</style>
            <div id="s"></div><div id="g"></div>"#,
        );
        resources
            .insert(
                "/css/theme.css",
                "text/css",
                b"#s { width: 30px; height: 30px; background-image: image-set(\"red.svg\" 1x, 'green.svg' 2x); }".to_vec(),
            )
            .expect("css");
        resources
            .insert("/css/red.svg", "image/svg+xml", svg_box("#ff0000", 30, 30))
            .expect("red");
        resources
            .insert(
                "/css/green.svg",
                "image/svg+xml",
                svg_box("#00aa00", 30, 30),
            )
            .expect("green");
        let mut browser = Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/index.html")
            .expect("nav");
        let mut host = EngineHost::with_scale(
            browser,
            Size {
                width: 40.0,
                height: 80.0,
            },
            2.0,
        );
        let c = render_frame(&mut host);
        assert_eq!(&pixel_at(&c, 30, 30)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&c, 30, 90)[..3], &[0, 0, 255]);
    }

    #[test]
    fn image_set_type_filtering_skips_unsupported_formats() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            #a { width: 30px; height: 30px; background-image: image-set(url("/1x.svg") 2x type("image/tiff"), url("/2x.svg") type("image/svg+xml") 2x); }
            #b { width: 30px; height: 30px; background-image: image-set("data:image/png;base64,iVBOR" 2x type("image/jxl"), url("/3x.svg") 1x type("image/svg+xml")); }
        </style><div id="a"></div><div id="b"></div>"#;
        let mut host = host_with_images(
            html,
            2.0,
            Size {
                width: 40.0,
                height: 80.0,
            },
        );
        let c = render_frame(&mut host);
        assert_eq!(&pixel_at(&c, 30, 30)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&c, 30, 90)[..3], &[0, 0, 255]);
    }

    #[test]
    fn image_set_scales_intrinsic_size_for_auto_background_size() {
        let html = r#"<style>
            * { margin: 0; padding: 0; }
            body { background: #ffffff; }
            #box { width: 40px; height: 40px; background-repeat: no-repeat; background-size: auto; background-image: image-set(url("/1x.svg") 1x, url("/big2x.svg") 2x); }
        </style><div id="box"></div>"#;
        // big2x.svg has natural 20x20 pixels at 2x resolution -> 10x10 CSS px
        let mut host = host_with_images(
            html,
            2.0,
            Size {
                width: 50.0,
                height: 50.0,
            },
        );
        let c = render_frame(&mut host);
        assert_eq!(&pixel_at(&c, 10, 10)[..3], &[0, 255, 0]);
        assert_eq!(&pixel_at(&c, 30, 30)[..3], &[255, 255, 255]);
    }

    #[test]
    fn image_set_works_with_mask_image_and_shorthand_background() {
        let data_half_1x = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='40'%20height='40'%3E%3Crect%20width='40'%20height='40'%20fill='white'/%3E%3C/svg%3E";
        let data_half_2x = "data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='40'%20height='40'%3E%3Crect%20width='20'%20height='40'%20fill='white'/%3E%3C/svg%3E";
        let html = format!(
            r#"<style>
                * {{ margin: 0; padding: 0; }}
                body {{ background: #ffffff; }}
                #bg {{ width: 40px; height: 20px; background: image-set(url("/1x.svg") 1x, url("/2x.svg") 2x) no-repeat #ff0000; }}
                #mk {{ width: 40px; height: 20px; background: #0000ff; mask-image: image-set("{data_half_1x}" 1x, "{data_half_2x}" 2x); mask-repeat: no-repeat; mask-size: auto; }}
            </style><div id="bg"></div><div id="mk"></div>"#
        );
        let mut host = host_with_images(
            &html,
            2.0,
            Size {
                width: 50.0,
                height: 50.0,
            },
        );
        let c = render_frame(&mut host);
        assert_eq!(&pixel_at(&c, 20, 20)[..3], &[0, 170, 0]);
        // mask is 40x40 at 2x -> 20x20 CSS px, left half (0..10 CSS = 0..20 phys) opaque blue, right white
        assert_eq!(&pixel_at(&c, 10, 50)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&c, 50, 50)[..3], &[255, 255, 255]);
    }

    #[test]
    fn image_set_at_supports_0x_valid_syntax_and_invalid_fallbacks() {
        assert_script_pass(
            r#"<style>#f { background-image: linear-gradient(red, red); background-image: image-set("bad" -2x); }</style>
            <div id="f"></div><div id="out"></div>
            <script>
                const ok = CSS.supports("background-image", 'image-set("a.png" 1x, "b.png" 2x)')
                    && CSS.supports("background-image", 'image-set("a.png" 0x, "b.png" 1x)')
                    && CSS.supports("background-image", 'image-set(url("a.png") type("image/png") 96dpi)')
                    && CSS.supports("mask-image", '-webkit-image-set("a.png" 1dppx)')
                    && !CSS.supports("background-image", 'image-set()')
                    && !CSS.supports("background-image", 'image-set("a.png" -1x)')
                    && !CSS.supports("background-image", 'image-set(image-set("a.png" 1x) 1x)')
                    && !CSS.supports("background-image", 'image-set("a.png" type(image/png))');
                const bg = getComputedStyle(document.getElementById("f")).backgroundImage;
                document.getElementById("out").textContent = (ok && bg.includes("linear-gradient")) ? "PASS" : ("FAIL:" + ok + ":" + bg);
            </script>"#,
        );
    }
}

mod css_quotes_and_typed_attr {
    use super::*;

    fn collect_text_by_id(doc: &Document, laid: &LayoutDocument, id: &str) -> String {
        let node = doc.find_element_by_id(id).expect(id);
        let mut stack = vec![&laid.root];
        let mut found = None;
        while let Some(b) = stack.pop() {
            if b.node == node {
                found = Some(b);
                break;
            }
            for child in b.children.iter().rev() {
                stack.push(child);
            }
        }
        let target = found.unwrap_or_else(|| panic!("missing box for #{id}"));
        let mut out = String::new();
        let mut sub = vec![target];
        while let Some(b) = sub.pop() {
            for run in &b.text {
                out.push_str(&run.text);
            }
            for ch in b.children.iter().rev() {
                sub.push(ch);
            }
        }
        out
    }

    fn layout_box_rect(
        doc: &Document,
        laid: &LayoutDocument,
        id: &str,
    ) -> (ceri_engine::Rect, f32) {
        let node = doc.find_element_by_id(id).expect(id);
        let mut stack = vec![&laid.root];
        while let Some(b) = stack.pop() {
            if b.node == node {
                return (b.rect, b.opacity);
            }
            for child in b.children.iter().rev() {
                stack.push(child);
            }
        }
        panic!("missing box for #{id}");
    }

    #[test]
    fn quotes_html_q_element_nesting_and_lang_auto_quotes() {
        let html = r#"<style>#hidden { display: none; }</style>
            <div id="en"><q>outer <q>inner</q></q></div>
            <div id="hidden"><q>ignored</q></div>
            <div id="fr" lang="fr"><q>bonjour</q></div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        let en = collect_text_by_id(&doc, &laid, "en");
        assert_eq!(en, "\u{201c}outer \u{2018}inner\u{2019}\u{201d}");
        let fr = collect_text_by_id(&doc, &laid, "fr");
        assert_eq!(fr, "\u{00ab}\u{00a0}bonjour\u{00a0}\u{00bb}");
    }

    #[test]
    fn quotes_custom_pairs_and_clamping_last_pair() {
        let html = r#"<style>#wrap { quotes: "[" "]" "<" ">"; }</style>
            <div id="wrap"><q>a <q>b <q>c</q></q></q></div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        let text = collect_text_by_id(&doc, &laid, "wrap");
        assert_eq!(text, "[a <b <c>>]");
    }

    #[test]
    fn quotes_none_and_no_open_no_close_quote_depth_control() {
        let html = r#"<style>
            #w { quotes: "[" "]" "(" ")"; }
            .skip::before { content: no-open-quote; }
            .skip::after { content: no-close-quote; }
            .q::before { content: open-quote; }
            .q::after { content: close-quote; }
            #none { quotes: none; }
            #unmatched::after { content: close-quote; }
        </style>
        <div id="w"><span id="unmatched">z</span><span class="skip"><span class="q">mid</span></span><span id="none"><q>flat</q></span></div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        let text = collect_text_by_id(&doc, &laid, "w");
        // unmatched close-quote inserts nothing; .skip advances depth 0->1 silently so .q gets () ; quotes:none emits ""
        assert_eq!(text, "z(mid)flat");
    }

    #[test]
    fn quotes_author_before_after_mixed_with_counters_and_attr() {
        let html = r#"<style>
            #list { counter-reset: item; quotes: "<<" ">>"; }
            .row { counter-increment: item; }
            .row::before { content: counter(item) ":" attr(data-k) " " open-quote; }
            .row::after { content: close-quote; }
        </style>
        <div id="list"><div class="row" data-k="A">one</div><div class="row" data-k="B">two</div></div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        let text = collect_text_by_id(&doc, &laid, "list");
        assert_eq!(text, "1:A <<one>>2:B <<two>>");
    }

    #[test]
    fn attr_omitted_and_raw_string_fallback_vs_non_content_restriction() {
        let html = r#"<style>
            * { margin: 0; }
            #c1::before { content: attr(data-msg, "fallback"); }
            #c2::before { content: attr(data-missing); }
            #box { width: 40px; height: 20px; width: attr(data-w); }
            #box2 { width: 40px; height: 20px; width: attr(data-w raw-string, 90px); }
        </style>
        <div id="c1"></div><div id="c2">end</div><div id="box" data-w="120px"></div><div id="box2" data-w="120px"></div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        assert_eq!(collect_text_by_id(&doc, &laid, "c1"), "fallback");
        assert_eq!(collect_text_by_id(&doc, &laid, "c2"), "end");
        // omitted / raw-string produces a string token, not a length, so #box stays 40px and #box2 keeps 40px (raw-string succeeds as string, fails width grammar)
        assert_eq!(layout_box_rect(&doc, &laid, "box").0.width, 400.0);
        assert_eq!(layout_box_rect(&doc, &laid, "box2").0.width, 400.0);
    }

    #[test]
    fn attr_unit_types_px_em_percent_and_calc() {
        let html = r#"<style>
            * { margin: 0; }
            #wrap { width: 200px; font-size: 20px; }
            #px { height: 10px; width: attr(data-w px); }
            #em { height: 10px; width: attr(data-w em); }
            #pct { height: 10px; width: attr(data-w %); }
            #clc { height: 10px; width: calc(attr(data-w px) + 15px); }
            #bad { height: 10px; width: attr(data-w px, 35px); }
        </style>
        <div id="wrap">
            <div id="px" data-w="75"></div>
            <div id="em" data-w="3"></div>
            <div id="pct" data-w="25"></div>
            <div id="clc" data-w="45"></div>
            <div id="bad" data-w="75px"></div>
        </div>"#;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        assert_eq!(layout_box_rect(&doc, &laid, "px").0.width, 75.0);
        assert_eq!(layout_box_rect(&doc, &laid, "em").0.width, 60.0);
        assert_eq!(layout_box_rect(&doc, &laid, "pct").0.width, 50.0);
        assert_eq!(layout_box_rect(&doc, &laid, "clc").0.width, 60.0);
        // "75px" is invalid for unit `px` (expects bare number), falling back to 35px
        assert_eq!(layout_box_rect(&doc, &laid, "bad").0.width, 35.0);
    }

    #[test]
    fn attr_number_integer_and_color_types_with_fallback() {
        let html = r##"<style>
            * { margin: 0; }
            #op { width: 20px; height: 20px; opacity: attr(data-op number, 0.25); }
            #flex { display: flex; }
            #a { width: 30px; height: 20px; order: attr(data-ord integer, 5); background: attr(data-bg color, #ff0000); }
            #b { width: 30px; height: 20px; order: 2; background: #00aa00; }
        </style>
        <div id="op" data-op="0.5"></div>
        <div id="flex"><div id="a" data-ord="notint" data-bg="#0000ff"></div><div id="b"></div></div>"##;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        assert!((layout_box_rect(&doc, &laid, "op").1 - 0.5).abs() < 1e-4);
        let (ra, _) = layout_box_rect(&doc, &laid, "a");
        let (rb, _) = layout_box_rect(&doc, &laid, "b");
        // data-ord="notint" falls back to integer 5, placing #a after #b (order 2)
        assert!(ra.x > rb.x, "a.x={} should be after b.x={}", ra.x, rb.x);
        let canvas = paint_html_doc(html, 80.0, 60.0);
        assert_eq!(&pixel_at(&canvas, 15, 30)[..3], &[0, 170, 0]);
        assert_eq!(&pixel_at(&canvas, 45, 30)[..3], &[0, 0, 255]);
    }

    #[test]
    fn attr_type_function_syntax_length_color_angle_universal() {
        let html = r##"<style>
            * { margin: 0; }
            #len { height: 20px; width: attr(data-w type(<length>), 10px); }
            #col { width: 20px; height: 20px; background: attr(data-c type(<color>), #00aa00); }
            #uni { height: 20px; width: attr(data-u type(*), 15px); }
            #fb { width: 20px; height: 20px; background: attr(data-c type(<color>), #ff0000); }
        </style>
        <div id="len" data-w="88px"></div>
        <div id="col" data-c="#0000ff"></div>
        <div id="uni" data-u="55px"></div>
        <div id="fb" data-c="badcolor"></div>"##;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        assert_eq!(layout_box_rect(&doc, &laid, "len").0.width, 88.0);
        assert_eq!(layout_box_rect(&doc, &laid, "uni").0.width, 55.0);
        let canvas = paint_html_doc(html, 100.0, 100.0);
        assert_eq!(&pixel_at(&canvas, 10, 30)[..3], &[0, 0, 255]);
        assert_eq!(&pixel_at(&canvas, 10, 70)[..3], &[255, 0, 0]);
    }

    #[test]
    fn attr_cache_isolation_across_same_class_siblings() {
        let html = r##"<style>
            * { margin: 0; }
            .same { height: 20px; width: attr(data-w px); background: attr(data-c color, #ff0000); }
        </style>
        <div id="s1" class="same" data-w="25" data-c="#ff0000"></div>
        <div id="s2" class="same" data-w="95" data-c="#00aa00"></div>"##;
        let doc = Document::parse(html).expect("doc");
        let sheet = Stylesheet::parse(&doc.style_text()).expect("sheet");
        let laid = layout(&doc, &sheet, VIEWPORT);
        assert_eq!(layout_box_rect(&doc, &laid, "s1").0.width, 25.0);
        assert_eq!(layout_box_rect(&doc, &laid, "s2").0.width, 95.0);
        let canvas = paint_html_doc(html, 120.0, 60.0);
        assert_eq!(&pixel_at(&canvas, 10, 10)[..3], &[255, 0, 0]);
        assert_eq!(&pixel_at(&canvas, 10, 30)[..3], &[0, 170, 0]);
    }

    #[test]
    fn attr_through_var_and_live_attribute_mutation_updates_layout() {
        let html = r#"<style>
            * { margin: 0; }
            #b { --val: attr(data-w px, 20px); width: var(--val); height: 20px; background: #0000ff; }
        </style><div id="b" data-w="30"></div>"#;
        let mut host = open_host(
            html,
            Size {
                width: 200.0,
                height: 60.0,
            },
        );
        let w1 = {
            let laid = host
                .browser_mut()
                .layout(Size {
                    width: 200.0,
                    height: 60.0,
                })
                .expect("l1");
            let doc = host.browser().document().expect("doc");
            let doc = doc.borrow();
            layout_box_rect(&doc, &laid, "b").0.width
        };
        assert_eq!(w1, 30.0);
        set_attr(&mut host, "b", "data-w", "110");
        let w2 = {
            let laid = host
                .browser_mut()
                .layout(Size {
                    width: 200.0,
                    height: 60.0,
                })
                .expect("l2");
            let doc = host.browser().document().expect("doc");
            let doc = doc.borrow();
            layout_box_rect(&doc, &laid, "b").0.width
        };
        assert_eq!(w2, 110.0);
    }

    #[test]
    fn quotes_and_typed_attr_at_supports_and_inheritance() {
        assert_script_pass(
            r#"<div id="out"></div>
            <script>
                const ok = CSS.supports("quotes", "auto")
                    && CSS.supports("quotes", "none")
                    && CSS.supports("quotes", '"[" "]" "<" ">"')
                    && !CSS.supports("quotes", '"single"')
                    && !CSS.supports("quotes", "bogus")
                    && CSS.supports("content", "attr(data-s)")
                    && CSS.supports("width", "attr(data-w px)")
                    && CSS.supports("color", "attr(data-c type(<color>), red)")
                    && CSS.supports("width", "attr(data-w type(*))")
                    && CSS.supports("width", "attr(data-c color)")
                    && !CSS.supports("width", 'attr(data-w type("<length>"))');
                document.getElementById("out").textContent = ok ? "PASS" : "FAIL";
            </script>"#,
        );
    }
}
