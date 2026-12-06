// self-contained wpt-style css and dom conformance suite exercising the public engine pipeline

use ceri_engine::{Browser, Canvas, EngineHost, InputEvent, ResourceBundle, Size};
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
