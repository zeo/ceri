// the devtools protocol calls a window's host answers: input as the window would deliver it,
// screenshots of what it would show, and the accessibility tree

use super::{
    AccessibilitySnapshot, EmulatedMetrics, EngineHost, InputEvent, InputResult, KeyModifiers,
    PointerButton, Press, PrintOptions, Toggle, pdf,
};
use crate::layout::Size;
use crate::navigation::TouchEventPoint;
use crate::png::encode_png;
use crate::script::{base64, frame_id};
use serde_json::{Value as Json, json};

type Failure = (i64, String);

const MAX_SHOT_SIDE: usize = 16_384;
const TOUCH_TAP_SLOP_PX: f32 = 10.0;

pub(super) struct AutomationReply {
    pub(super) id: u64,
    pub(super) answer: Result<Json, Failure>,
    pub(super) input: Option<InputResult>,
}

fn merge_input(first: InputResult, second: InputResult) -> InputResult {
    InputResult {
        handled: first.handled || second.handled,
        tasks_run: first.tasks_run + second.tasks_run,
        frame_requested: first.frame_requested || second.frame_requested,
        link: match second.cursor {
            Some(_) => second.link,
            None => first.link,
        },
        dragged: second.dragged.or(first.dragged),
        context_menu: second.context_menu.or(first.context_menu),
        cursor: second.cursor.or(first.cursor),
        region: second.region.or(first.region),
        ime_cursor_area: second.ime_cursor_area.or(first.ime_cursor_area),
    }
}

impl EngineHost {
    // the id, answer and any host input result of a message the host owns, or none for the browser
    pub(super) fn automation_call(&mut self, text: &str) -> Option<AutomationReply> {
        let message = serde_json::from_str::<Json>(text).ok()?;
        let method = message["method"].as_str()?;
        if !method.starts_with("Input.")
            && !method.starts_with("Accessibility.")
            && !matches!(
                method,
                "Page.captureScreenshot"
                    | "Page.getLayoutMetrics"
                    | "Page.printToPDF"
                    | "Emulation.setDeviceMetricsOverride"
                    | "Emulation.clearDeviceMetricsOverride"
                    | "Emulation.setTouchEmulationEnabled"
            )
        {
            return None;
        }
        let id = message["id"].as_u64()?;
        let params = &message["params"];
        let finish_input = |result: Result<InputResult, Failure>| match result {
            Ok(input) => (Ok(json!({})), Some(input)),
            Err(error) => (Err(error), None),
        };
        let (answer, input) = match method {
            "Page.captureScreenshot" => (self.screenshot(params), None),
            "Page.getLayoutMetrics" => (self.layout_metrics(), None),
            "Page.printToPDF" => (self.print_to_pdf(params), None),
            "Emulation.setDeviceMetricsOverride" => {
                (self.set_device_metrics_override(params), None)
            }
            "Emulation.clearDeviceMetricsOverride" => (self.clear_device_metrics_override(), None),
            "Emulation.setTouchEmulationEnabled" => (validate_touch_emulation(params), None),
            "Accessibility.enable" | "Accessibility.disable" => (Ok(json!({})), None),
            "Accessibility.getFullAXTree" => (self.ax_full_tree(params), None),
            "Accessibility.getRootAXNode" => (self.ax_root_node(params), None),
            "Accessibility.getChildAXNodes" => (self.ax_child_nodes(params), None),
            "Accessibility.getPartialAXTree" => (self.ax_partial_tree(params), None),
            "Accessibility.queryAXTree" => (self.ax_query_tree(params), None),
            "Input.dispatchMouseEvent" => finish_input(self.mouse(params)),
            "Input.dispatchKeyEvent" => finish_input(self.key(params)),
            "Input.dispatchTouchEvent" => finish_input(self.touch(params)),
            "Input.insertText" => {
                let text = params["text"].as_str().unwrap_or_default().to_string();
                finish_input(self.deliver(InputEvent::TextInput { text }))
            }
            _ => (Err((-32601, format!("'{method}' wasn't found"))), None),
        };
        Some(AutomationReply { id, answer, input })
    }

    fn deliver(&mut self, event: InputEvent) -> Result<InputResult, Failure> {
        self.input(event)
            .map_err(|error| (-32000, error.to_string()))
    }

    fn apply_button_mask(&mut self, mask: u8) {
        self.browser.set_pointer_button(0, mask & 1 != 0);
        self.browser.set_pointer_button(2, mask & 2 != 0);
        self.browser.set_pointer_button(1, mask & 4 != 0);
    }

    fn mouse(&mut self, params: &Json) -> Result<InputResult, Failure> {
        let (x, y) = (number(&params["x"])?, number(&params["y"])?);
        let button = match params["button"].as_str().unwrap_or("none") {
            "left" => Some(PointerButton::Primary),
            "middle" => Some(PointerButton::Auxiliary),
            "right" => Some(PointerButton::Secondary),
            _ => None,
        };
        let pressed = |button: Option<PointerButton>| {
            button.ok_or((-32602, "Invalid parameters: button".to_string()))
        };
        let modifiers = decode_modifiers(params);
        let previous_modifiers = self.browser.pointer_modifiers();
        self.browser.set_pointer_modifiers(modifiers);
        let outcome = (|| -> Result<InputResult, Failure> {
            match params["type"].as_str().unwrap_or_default() {
                "mouseMoved" => {
                    let explicit_buttons =
                        json_u64(&params["buttons"]).map(|bits| (bits & 0x7) as u8);
                    let previous_buttons = self.pointer_buttons;
                    if let Some(mask) = explicit_buttons {
                        self.apply_button_mask(mask);
                    }
                    let moved = self.deliver(InputEvent::PointerMove { x, y });
                    if explicit_buttons.is_some() {
                        self.apply_button_mask(previous_buttons);
                    }
                    moved
                }
                "mousePressed" => {
                    let button = pressed(button)?;
                    // the press series is the protocol's clickCount, not the host clock's guess
                    let count = json_u64(&params["clickCount"])
                        .unwrap_or(1)
                        .clamp(1, u32::MAX as u64) as u32;
                    self.last_press = (count > 1).then_some(Press {
                        time: self.clock,
                        x,
                        y,
                        count: count - 1,
                    });
                    self.deliver(InputEvent::PointerDown { x, y, button })
                }
                // a window follows a primary release with its click, unless click count is zero
                "mouseReleased" => {
                    let button = pressed(button)?;
                    let explicit_count = json_u64(&params["clickCount"]);
                    let up = self.deliver(InputEvent::PointerUp { x, y, button })?;
                    match button {
                        PointerButton::Primary if explicit_count == Some(0) => Ok(up),
                        PointerButton::Primary => {
                            if let Some(count) = explicit_count {
                                self.last_press = Some(Press {
                                    time: self.clock,
                                    x,
                                    y,
                                    count: count.clamp(1, u32::MAX as u64) as u32,
                                });
                            }
                            Ok(merge_input(up, self.deliver(InputEvent::Click { x, y })?))
                        }
                        _ => Ok(up),
                    }
                }
                "mouseWheel" => self.deliver(InputEvent::Scroll {
                    x,
                    y,
                    delta_x: params["deltaX"].as_f64().unwrap_or_default() as f32,
                    delta_y: params["deltaY"].as_f64().unwrap_or_default() as f32,
                }),
                _ => Err((-32602, "Invalid parameters: type".to_string())),
            }
        })();
        self.browser.set_pointer_modifiers(previous_modifiers);
        outcome
    }

    fn key(&mut self, params: &Json) -> Result<InputResult, Failure> {
        let modifiers = decode_modifiers(params);
        let kind = params["type"].as_str().unwrap_or_default();
        let text = params["text"]
            .as_str()
            .or_else(|| {
                (kind == "char")
                    .then(|| params["unmodifiedText"].as_str())
                    .flatten()
            })
            .unwrap_or_default()
            .to_string();
        let raw_code = params["code"].as_str().unwrap_or_default();
        let vk = json_u64(&params["windowsVirtualKeyCode"]);
        let key = match params["key"].as_str() {
            Some(key) if !key.is_empty() => key.to_string(),
            _ if !text.is_empty() && !text.chars().all(char::is_control) => text.clone(),
            _ => key_from_code(raw_code, modifiers.shift)
                .or_else(|| vk.and_then(|code| key_from_vk(code, modifiers.shift)))
                .unwrap_or_else(|| text.clone()),
        };
        let code = if !raw_code.is_empty() {
            raw_code.to_string()
        } else {
            code_from_key(&key).unwrap_or_default().to_string()
        };
        let repeat = params["autoRepeat"] == true;
        match kind {
            // a keyDown carrying text is a raw key and its character, as a window gets them;
            // control/meta shortcuts and control characters do not insert typed text
            "keyDown" | "rawKeyDown" => {
                let down = self.deliver(InputEvent::Key {
                    key,
                    code,
                    modifiers,
                    repeat,
                    pressed: true,
                })?;
                let emits_text = kind == "keyDown"
                    && !modifiers.control
                    && !modifiers.meta
                    && !text.is_empty()
                    && !text.chars().all(char::is_control);
                match emits_text {
                    true => Ok(merge_input(
                        down,
                        self.deliver(InputEvent::TextInput { text })?,
                    )),
                    false => Ok(down),
                }
            }
            "keyUp" => self.deliver(InputEvent::Key {
                key,
                code,
                modifiers,
                repeat,
                pressed: false,
            }),
            "char" => self.deliver(InputEvent::TextInput { text }),
            _ => Err((-32602, "Invalid parameters: type".to_string())),
        }
    }

    fn ax_full_tree(&self, params: &Json) -> Result<Json, Failure> {
        validate_frame_id(params)?;
        let Some(snapshot) = self.accessibility_snapshot() else {
            return Ok(json!({ "nodes": [] }));
        };
        if snapshot.nodes.is_empty() {
            return Ok(json!({ "nodes": [] }));
        }
        let max_depth = params["depth"]
            .as_i64()
            .filter(|&depth| depth >= 0)
            .map(|depth| depth as usize);
        let mut out = Vec::new();
        collect_ax_subtree(&snapshot, 0, 0, max_depth, &mut out);
        Ok(json!({ "nodes": out }))
    }

    fn ax_root_node(&self, params: &Json) -> Result<Json, Failure> {
        validate_frame_id(params)?;
        let Some(snapshot) = self
            .accessibility_snapshot()
            .filter(|s| !s.nodes.is_empty())
        else {
            return Err((-32000, "Accessibility tree is not available".to_string()));
        };
        Ok(json!({ "node": ax_node_json(&snapshot, 0, true) }))
    }

    fn ax_child_nodes(&self, params: &Json) -> Result<Json, Failure> {
        validate_frame_id(params)?;
        let raw = parse_ax_node_id(&params["id"])
            .ok_or((-32602, "Invalid parameters: id".to_string()))?;
        let Some(snapshot) = self.accessibility_snapshot() else {
            return Ok(json!({ "nodes": [] }));
        };
        let index = snapshot.index_of(raw).ok_or((
            -32000,
            "No accessibility node with given id found".to_string(),
        ))?;
        let children: Vec<Json> = snapshot
            .children_of(index)
            .into_iter()
            .map(|child| ax_node_json(&snapshot, child, true))
            .collect();
        Ok(json!({ "nodes": children }))
    }

    fn ax_partial_tree(&self, params: &Json) -> Result<Json, Failure> {
        let Some(snapshot) = self
            .accessibility_snapshot()
            .filter(|s| !s.nodes.is_empty())
        else {
            return Ok(json!({ "nodes": [] }));
        };
        let fetch_relatives = params["fetchRelatives"].as_bool().unwrap_or(true);
        let target_index = match ax_target_raw(params) {
            Some(raw) => snapshot
                .index_of(raw)
                .ok_or((-32000, "No node with given id found".to_string()))?,
            None => 0,
        };
        let mut indices = Vec::new();
        if fetch_relatives {
            let mut chain = Vec::new();
            let mut cursor = Some(target_index);
            while let Some(idx) = cursor {
                chain.push(idx);
                cursor = snapshot.nodes[idx].parent;
            }
            for idx in chain.into_iter().rev() {
                push_unique(&mut indices, idx);
                if let Some(parent) = snapshot.nodes[idx].parent {
                    for sibling in snapshot.children_of(parent) {
                        push_unique(&mut indices, sibling);
                    }
                }
            }
            for child in snapshot.children_of(target_index) {
                push_unique(&mut indices, child);
            }
        } else {
            indices.push(target_index);
        }
        indices.sort_unstable();
        let nodes: Vec<Json> = indices
            .into_iter()
            .map(|idx| ax_node_json(&snapshot, idx, true))
            .collect();
        Ok(json!({ "nodes": nodes }))
    }

    fn ax_query_tree(&self, params: &Json) -> Result<Json, Failure> {
        let Some(snapshot) = self
            .accessibility_snapshot()
            .filter(|s| !s.nodes.is_empty())
        else {
            return Ok(json!({ "nodes": [] }));
        };
        let root_index = match ax_target_raw(params) {
            Some(raw) => snapshot
                .index_of(raw)
                .ok_or((-32000, "No node with given id found".to_string()))?,
            None => 0,
        };
        let wanted_name = params["accessibleName"].as_str();
        let wanted_role = params["role"].as_str();
        let mut stack = vec![root_index];
        let mut matched = Vec::new();
        while let Some(idx) = stack.pop() {
            let node = &snapshot.nodes[idx];
            let cdp_role = cdp_ax_role(&node.role, idx == 0);
            let name_ok = wanted_name.is_none_or(|name| node.name == name);
            let role_ok = wanted_role.is_none_or(|role| {
                node.role.eq_ignore_ascii_case(role) || cdp_role.eq_ignore_ascii_case(role)
            });
            if name_ok && role_ok {
                matched.push(ax_node_json(&snapshot, idx, true));
            }
            let children = snapshot.children_of(idx);
            for child in children.into_iter().rev() {
                stack.push(child);
            }
        }
        Ok(json!({ "nodes": matched }))
    }

    // the viewport and the document's scrolled extent, in css pixels and, for the older names,
    // device pixels
    fn layout_metrics(&mut self) -> Result<Json, Failure> {
        let layout = self
            .browser
            .layout(self.viewport)
            .map_err(|error| (-32000, error.to_string()))?;
        let (x, y) = self.browser.document_scroll();
        // the client size leaves out the root's scrollbars, as chrome reports it
        let port = crate::layout::scrollbar_metrics(&layout.root).scrollport;
        let (width, height) = (port.width, port.height);
        let content = layout.root.scroll_content;
        let (content_width, content_height) =
            (content.width.max(width), content.height.max(height));
        let viewport = |scale: f32| {
            json!({
                "pageX": x * scale,
                "pageY": y * scale,
                "clientWidth": width * scale,
                "clientHeight": height * scale,
            })
        };
        let visual = |scale: f32| {
            json!({
                "offsetX": 0,
                "offsetY": 0,
                "pageX": x * scale,
                "pageY": y * scale,
                "clientWidth": width * scale,
                "clientHeight": height * scale,
                "scale": 1,
                "zoom": 1,
            })
        };
        let size = |scale: f32| json!({ "x": 0, "y": 0, "width": content_width * scale, "height": content_height * scale });
        Ok(json!({
            "layoutViewport": viewport(self.scale),
            "visualViewport": visual(self.scale),
            "contentSize": size(self.scale),
            "cssLayoutViewport": viewport(1.0),
            "cssVisualViewport": visual(1.0),
            "cssContentSize": size(1.0),
        }))
    }

    // the viewport as the window shows it, or the part of it a clip names in page pixels
    fn screenshot(&mut self, params: &Json) -> Result<Json, Failure> {
        let jpeg = match params["format"].as_str() {
            None | Some("png") => false,
            Some("jpeg") => true,
            Some(_) => {
                return Err((
                    -32000,
                    "Only png and jpeg screenshots are supported".to_string(),
                ));
            }
        };
        let failed = |error: crate::navigation::NavigationError| (-32000, error.to_string());
        self.pump_workers().map_err(failed)?;
        let (canvas, _) = self
            .browser
            .paint_planes(self.viewport, self.scale, false)
            .map_err(failed)?;
        let (width, height) = (canvas.width() as usize, canvas.height() as usize);
        let pixels = canvas.rgba_pixels();
        let clip = &params["clip"];
        let (left, top, right, bottom, zoom) = if clip.is_object() {
            let (scroll_x, scroll_y) = self.browser.document_scroll();
            let x = (number(&clip["x"])? - scroll_x) * self.scale;
            let y = (number(&clip["y"])? - scroll_y) * self.scale;
            let (w, h) = (
                number(&clip["width"])? * self.scale,
                number(&clip["height"])? * self.scale,
            );
            let zoom = clip["scale"].as_f64().unwrap_or(1.0) as f32;
            let outside =
                x < -0.5 || y < -0.5 || x + w > width as f32 + 0.5 || y + h > height as f32 + 0.5;
            // the output side is capped as the decoders cap images, so a scale can't blow it up
            let too_big = (w * zoom).max(h * zoom) > MAX_SHOT_SIDE as f32;
            if outside || zoom.is_nan() || zoom <= 0.0 || w < 1.0 || h < 1.0 || too_big {
                return Err((
                    -32000,
                    "Only clips inside the viewport can be captured".to_string(),
                ));
            }
            let left = (x.round().max(0.0) as usize).min(width - 1);
            let top = (y.round().max(0.0) as usize).min(height - 1);
            let right = ((x + w).round() as usize).clamp(left + 1, width);
            let bottom = ((y + h).round() as usize).clamp(top + 1, height);
            (left, top, right, bottom, zoom)
        } else {
            (0, 0, width, height, 1.0)
        };
        // a clip's scale resamples the cut to the nearest pixel, as a css zoom of it would show
        let out_width = (((right - left) as f32 * zoom).round() as usize).max(1);
        let out_height = (((bottom - top) as f32 * zoom).round() as usize).max(1);
        let mut out = Vec::with_capacity(out_width * out_height * 3);
        for row in 0..out_height {
            let source_y = top + (row * (bottom - top) / out_height);
            for column in 0..out_width {
                let source_x = left + (column * (right - left) / out_width);
                let at = (source_y * width + source_x) * 4;
                out.extend_from_slice(&pixels[at..at + 3]);
            }
        }
        let (out_width, out_height) = (out_width as u32, out_height as u32);
        let encoded = if jpeg {
            // chromium's default quality when the caller names none
            let quality = params["quality"].as_u64().unwrap_or(80).min(100) as u8;
            crate::jpeg::encode_jpeg(out_width, out_height, &out, quality)
                .ok_or((-32000, "The screenshot could not be encoded".to_string()))?
        } else {
            encode_png(out_width, out_height, 3, &out)
        };
        Ok(json!({ "data": base64(&encoded) }))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn print_to_pdf(&mut self, params: &Json) -> Result<Json, Failure> {
        let opt_f64 = |key: &str, default: f64| -> Result<f64, Failure> {
            match params.get(key) {
                None | Some(Json::Null) => Ok(default),
                Some(v) => v
                    .as_f64()
                    .filter(|n| n.is_finite())
                    .ok_or((-32602, format!("Invalid parameters: {key}"))),
            }
        };
        let opt_bool = |key: &str, default: bool| -> Result<bool, Failure> {
            match params.get(key) {
                None | Some(Json::Null) => Ok(default),
                Some(v) => v
                    .as_bool()
                    .ok_or((-32602, format!("Invalid parameters: {key}"))),
            }
        };
        let landscape = opt_bool("landscape", false)?;
        let print_background = opt_bool("printBackground", false)?;
        let scale = opt_f64("scale", 1.0)?;
        if !(0.1..=2.0).contains(&scale) {
            return Err((
                -32602,
                "Invalid parameters: scale must be between 0.1 and 2".to_string(),
            ));
        }
        let paper_width_in = opt_f64("paperWidth", 8.5)?;
        let paper_height_in = opt_f64("paperHeight", 11.0)?;
        let margin_top_in = opt_f64("marginTop", 0.4)?;
        let margin_bottom_in = opt_f64("marginBottom", 0.4)?;
        let margin_left_in = opt_f64("marginLeft", 0.4)?;
        let margin_right_in = opt_f64("marginRight", 0.4)?;
        let page_ranges = match params.get("pageRanges") {
            None | Some(Json::Null) => "",
            Some(v) => v
                .as_str()
                .ok_or((-32602, "Invalid parameters: pageRanges".to_string()))?,
        };

        let options = PrintOptions {
            paper_width_pt: (paper_width_in * 72.0) as f32,
            paper_height_pt: (paper_height_in * 72.0) as f32,
            margins_pt: [
                (margin_top_in * 72.0) as f32,
                (margin_right_in * 72.0) as f32,
                (margin_bottom_in * 72.0) as f32,
                (margin_left_in * 72.0) as f32,
            ],
            landscape,
            scale: scale as f32,
            print_background,
            ..PrintOptions::letter()
        };
        options.validate().map_err(|error| (-32602, error))?;
        let mut doc = self
            .render_print_pages(options)
            .map_err(|error| (-32000, error))?;
        if !page_ranges.trim().is_empty() {
            let indices = parse_page_ranges(page_ranges, doc.pages.len())?;
            doc.pages = indices
                .into_iter()
                .map(|idx| doc.pages[idx].clone())
                .collect();
        }
        let bytes = pdf::encode_pdf(&doc).map_err(|error| (-32000, error))?;
        Ok(json!({ "data": base64(&bytes) }))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn set_device_metrics_override(&mut self, params: &Json) -> Result<Json, Failure> {
        let req_nonneg = |key: &str, max: f64| -> Result<f64, Failure> {
            params
                .get(key)
                .and_then(Json::as_f64)
                .filter(|&v| v.is_finite() && v >= 0.0 && v <= max)
                .ok_or((-32602, format!("Invalid parameters: {key}")))
        };
        let width = req_nonneg("width", 10_000_000.0)?;
        let height = req_nonneg("height", 10_000_000.0)?;
        let dsf = req_nonneg("deviceScaleFactor", 16.0)?;
        let mobile = match params.get("mobile") {
            None | Some(Json::Null) => false,
            Some(v) => v
                .as_bool()
                .ok_or((-32602, "Invalid parameters: mobile".to_string()))?,
        };
        let screen_w = params
            .get("screenWidth")
            .and_then(Json::as_f64)
            .filter(|&v| v.is_finite() && v > 0.0 && v <= 10_000_000.0)
            .map(|v| v as f32);
        let screen_h = params
            .get("screenHeight")
            .and_then(Json::as_f64)
            .filter(|&v| v.is_finite() && v > 0.0 && v <= 10_000_000.0)
            .map(|v| v as f32);

        if width == 0.0 && height == 0.0 && dsf == 0.0 && screen_w.is_none() && screen_h.is_none() {
            return self.clear_device_metrics_override();
        }

        let orig = *self.emulated_metrics.get_or_insert(EmulatedMetrics {
            viewport: self.viewport,
            scale: self.scale,
            display: self.browser.display(),
        });
        let target_viewport = Size {
            width: if width > 0.0 {
                width as f32
            } else {
                orig.viewport.width
            },
            height: if height > 0.0 {
                height as f32
            } else {
                orig.viewport.height
            },
        };
        let target_scale = if dsf > 0.0 { dsf as f32 } else { orig.scale };

        self.deliver(InputEvent::ScaleChanged(target_scale))?;
        self.deliver(InputEvent::Resize(target_viewport))?;
        let display_size = match (screen_w, screen_h) {
            (Some(sw), Some(sh)) => Some((sw, sh)),
            (Some(sw), None) => Some((sw, target_viewport.height)),
            (None, Some(sh)) => Some((target_viewport.width, sh)),
            (None, None) if mobile => Some((target_viewport.width, target_viewport.height)),
            (None, None) => None,
        };
        if let Some((sw, sh)) = display_size {
            self.deliver(InputEvent::Display {
                size: (sw, sh),
                available: [0.0, 0.0, sw, sh],
            })?;
        }
        Ok(json!({}))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn clear_device_metrics_override(&mut self) -> Result<Json, Failure> {
        if let Some(orig) = self.emulated_metrics.take() {
            self.deliver(InputEvent::ScaleChanged(orig.scale))?;
            self.deliver(InputEvent::Resize(orig.viewport))?;
            if let Some((size, available)) = orig.display {
                self.deliver(InputEvent::Display { size, available })?;
            } else {
                self.browser.clear_display();
            }
        }
        Ok(json!({}))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn touch(&mut self, params: &Json) -> Result<InputResult, Failure> {
        let kind = params["type"].as_str().unwrap_or_default();
        let dom_event = match kind {
            "touchStart" => "touchstart",
            "touchMove" => "touchmove",
            "touchEnd" => "touchend",
            "touchCancel" => "touchcancel",
            _ => return Err((-32602, "Invalid parameters: type".to_string())),
        };
        let raw_points = params["touchPoints"]
            .as_array()
            .ok_or((-32602, "Invalid parameters: touchPoints".to_string()))?;
        if matches!(kind, "touchStart" | "touchMove") && raw_points.is_empty() {
            return Err((
                -32602,
                format!("Invalid parameters: {kind} requires at least one touch point"),
            ));
        }
        let mut parsed = Vec::with_capacity(raw_points.len());
        for (idx, point) in raw_points.iter().enumerate() {
            let x = number(&point["x"])?;
            let y = number(&point["y"])?;
            if !x.is_finite() || !y.is_finite() {
                return Err((
                    -32602,
                    "Invalid parameters: touch point coordinates".to_string(),
                ));
            }
            let identifier = point["id"]
                .as_i64()
                .or_else(|| json_u64(&point["id"]).map(|v| v as i64))
                .unwrap_or(idx as i64);
            let radius_x = point["radiusX"]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(1.0) as f32;
            let radius_y = point["radiusY"]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(1.0) as f32;
            let rotation_angle = point["rotationAngle"]
                .as_f64()
                .filter(|v| v.is_finite())
                .unwrap_or(0.0) as f32;
            let force = point["force"]
                .as_f64()
                .filter(|v| v.is_finite())
                .unwrap_or(0.0) as f32;
            parsed.push((identifier, x, y, radius_x, radius_y, rotation_angle, force));
        }

        let modifiers = decode_modifiers(params);
        let previous_modifiers = self.browser.pointer_modifiers();
        self.browser.set_pointer_modifiers(modifiers);
        let outcome = (|| -> Result<InputResult, Failure> {
            let mut result = InputResult::default();
            match kind {
                "touchStart" => {
                    let mut changed = Vec::with_capacity(parsed.len());
                    for (id, x, y, rx, ry, rot, force) in parsed {
                        let Some(target) = self
                            .browser
                            .hit_test_element(self.viewport, x, y)
                            .map_err(|error| (-32000, error.to_string()))?
                        else {
                            continue;
                        };
                        let pt = TouchEventPoint {
                            identifier: id,
                            target,
                            client_x: x,
                            client_y: y,
                            radius_x: rx,
                            radius_y: ry,
                            rotation_angle: rot,
                            force,
                        };
                        if let Some(existing) =
                            self.active_touches.iter_mut().find(|t| t.identifier == id)
                        {
                            *existing = pt.clone();
                        } else {
                            self.active_touches.push(pt.clone());
                        }
                        changed.push(pt);
                    }
                    if let Some(first) = changed.first() {
                        let (dispatched, prevented) = self
                            .browser
                            .dispatch_touch_event(
                                first.target,
                                dom_event,
                                &self.active_touches,
                                &changed,
                                modifiers,
                            )
                            .map_err(|error| (-32000, error.to_string()))?;
                        result.handled |= dispatched;
                        result.frame_requested |= dispatched;
                        if prevented {
                            self.touch_prevented = true;
                            self.touch_tap_start = None;
                        } else if self.active_touches.len() == 1 {
                            self.touch_prevented = false;
                            self.touch_tap_start =
                                Some((first.identifier, first.client_x, first.client_y));
                            let down = self.deliver(InputEvent::PointerDown {
                                x: first.client_x,
                                y: first.client_y,
                                button: PointerButton::Primary,
                            })?;
                            result = merge_input(result, down);
                        } else {
                            self.touch_tap_start = None;
                        }
                    }
                }
                "touchMove" => {
                    let mut changed = Vec::with_capacity(parsed.len());
                    for (id, x, y, rx, ry, rot, force) in parsed {
                        if let Some(existing) =
                            self.active_touches.iter_mut().find(|t| t.identifier == id)
                        {
                            existing.client_x = x;
                            existing.client_y = y;
                            existing.radius_x = rx;
                            existing.radius_y = ry;
                            existing.rotation_angle = rot;
                            existing.force = force;
                            changed.push(existing.clone());
                        } else if let Some(target) = self
                            .browser
                            .hit_test_element(self.viewport, x, y)
                            .map_err(|error| (-32000, error.to_string()))?
                        {
                            let pt = TouchEventPoint {
                                identifier: id,
                                target,
                                client_x: x,
                                client_y: y,
                                radius_x: rx,
                                radius_y: ry,
                                rotation_angle: rot,
                                force,
                            };
                            self.active_touches.push(pt.clone());
                            changed.push(pt);
                        }
                    }
                    if let Some(first) = changed.first() {
                        let (dispatched, prevented) = self
                            .browser
                            .dispatch_touch_event(
                                first.target,
                                dom_event,
                                &self.active_touches,
                                &changed,
                                modifiers,
                            )
                            .map_err(|error| (-32000, error.to_string()))?;
                        result.handled |= dispatched;
                        result.frame_requested |= dispatched;
                        if prevented {
                            self.touch_prevented = true;
                        }
                        if let Some((tap_id, sx, sy)) = self.touch_tap_start
                            && tap_id == first.identifier
                            && (first.client_x - sx).hypot(first.client_y - sy) > TOUCH_TAP_SLOP_PX
                        {
                            self.touch_tap_start = None;
                        }
                        if !self.touch_prevented && self.active_touches.len() == 1 {
                            let moved = self.deliver(InputEvent::PointerMove {
                                x: first.client_x,
                                y: first.client_y,
                            })?;
                            result = merge_input(result, moved);
                        }
                    }
                }
                "touchEnd" | "touchCancel" => {
                    let mut changed = Vec::new();
                    if parsed.is_empty() {
                        changed = std::mem::take(&mut self.active_touches);
                    } else if !self.active_touches.is_empty() {
                        let incoming_ids: Vec<i64> = parsed.iter().map(|p| p.0).collect();
                        let any_absent = self
                            .active_touches
                            .iter()
                            .any(|t| !incoming_ids.contains(&t.identifier));
                        if any_absent {
                            // cdp convention: touchPoints carries the remaining active touches
                            let mut remaining = Vec::new();
                            for mut t in std::mem::take(&mut self.active_touches) {
                                if let Some(&(_, x, y, rx, ry, rot, force)) =
                                    parsed.iter().find(|p| p.0 == t.identifier)
                                {
                                    t.client_x = x;
                                    t.client_y = y;
                                    t.radius_x = rx;
                                    t.radius_y = ry;
                                    t.rotation_angle = rot;
                                    t.force = force;
                                    remaining.push(t);
                                } else {
                                    changed.push(t);
                                }
                            }
                            self.active_touches = remaining;
                        } else {
                            // client passed the ending touch point(s) directly
                            let mut remaining = Vec::new();
                            for mut t in std::mem::take(&mut self.active_touches) {
                                if let Some(&(_, x, y, rx, ry, rot, force)) =
                                    parsed.iter().find(|p| p.0 == t.identifier)
                                {
                                    t.client_x = x;
                                    t.client_y = y;
                                    t.radius_x = rx;
                                    t.radius_y = ry;
                                    t.rotation_angle = rot;
                                    t.force = force;
                                    changed.push(t);
                                } else {
                                    remaining.push(t);
                                }
                            }
                            self.active_touches = remaining;
                        }
                    } else {
                        for (id, x, y, rx, ry, rot, force) in parsed {
                            if let Some(target) = self
                                .browser
                                .hit_test_element(self.viewport, x, y)
                                .map_err(|error| (-32000, error.to_string()))?
                            {
                                changed.push(TouchEventPoint {
                                    identifier: id,
                                    target,
                                    client_x: x,
                                    client_y: y,
                                    radius_x: rx,
                                    radius_y: ry,
                                    rotation_angle: rot,
                                    force,
                                });
                            }
                        }
                    }

                    if let Some(first) = changed.first() {
                        let (dispatched, prevented) = self
                            .browser
                            .dispatch_touch_event(
                                first.target,
                                dom_event,
                                &self.active_touches,
                                &changed,
                                modifiers,
                            )
                            .map_err(|error| (-32000, error.to_string()))?;
                        result.handled |= dispatched;
                        result.frame_requested |= dispatched;
                        if kind == "touchEnd" && self.active_touches.is_empty() {
                            let tap = self.touch_tap_start.take();
                            let was_prevented = self.touch_prevented || prevented;
                            self.touch_prevented = false;
                            if !was_prevented && changed.len() == 1 {
                                let up = self.deliver(InputEvent::PointerUp {
                                    x: first.client_x,
                                    y: first.client_y,
                                    button: PointerButton::Primary,
                                })?;
                                result = merge_input(result, up);
                                if let Some((tap_id, sx, sy)) = tap
                                    && tap_id == first.identifier
                                    && (first.client_x - sx).hypot(first.client_y - sy)
                                        <= TOUCH_TAP_SLOP_PX
                                {
                                    let click = self.deliver(InputEvent::Click {
                                        x: first.client_x,
                                        y: first.client_y,
                                    })?;
                                    result = merge_input(result, click);
                                }
                            }
                        } else if kind == "touchCancel" && self.active_touches.is_empty() {
                            self.touch_tap_start = None;
                            self.touch_prevented = false;
                        }
                    } else if self.active_touches.is_empty() {
                        self.touch_tap_start = None;
                        self.touch_prevented = false;
                    }
                }
                _ => {}
            }
            Ok(result)
        })();
        self.browser.set_pointer_modifiers(previous_modifiers);
        outcome
    }
}

fn validate_touch_emulation(params: &Json) -> Result<Json, Failure> {
    if params.get("enabled").and_then(Json::as_bool).is_none() {
        return Err((-32602, "Invalid parameters: enabled".to_string()));
    }
    Ok(json!({}))
}

fn parse_page_ranges(spec: &str, total: usize) -> Result<Vec<usize>, Failure> {
    if total == 0 {
        return Err((-32000, "Document has zero pages".to_string()));
    }
    let mut selected = vec![false; total];
    for part in spec.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err((-32602, "Page range syntax error".to_string()));
        }
        if let Some((a, b)) = token.split_once('-') {
            if b.contains('-') {
                return Err((-32602, "Page range syntax error".to_string()));
            }
            let a = a.trim();
            let b = b.trim();
            let start = if a.is_empty() {
                1usize
            } else {
                a.parse::<usize>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or((-32602, "Page range syntax error".to_string()))?
            };
            let end = if b.is_empty() {
                total
            } else {
                b.parse::<usize>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or((-32602, "Page range syntax error".to_string()))?
            };
            if start > end {
                return Err((-32602, "Page range syntax error".to_string()));
            }
            if start > total {
                return Err((-32602, "Page range exceeds page count".to_string()));
            }
            for page in start..=end.min(total) {
                selected[page - 1] = true;
            }
        } else {
            let page = token
                .parse::<usize>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or((-32602, "Page range syntax error".to_string()))?;
            if page > total {
                return Err((-32602, "Page range exceeds page count".to_string()));
            }
            selected[page - 1] = true;
        }
    }
    let indices: Vec<usize> = selected
        .into_iter()
        .enumerate()
        .filter_map(|(i, keep)| keep.then_some(i))
        .collect();
    if indices.is_empty() {
        return Err((-32602, "Page range selected no pages".to_string()));
    }
    Ok(indices)
}

fn json_u64(value: &Json) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|&v| v.is_finite() && v >= 0.0 && v.fract() == 0.0 && v <= u64::MAX as f64)
            .map(|v| v as u64)
    })
}

fn decode_modifiers(params: &Json) -> KeyModifiers {
    let flags = json_u64(&params["modifiers"]).unwrap_or_default();
    KeyModifiers {
        alt: flags & 1 != 0,
        control: flags & 2 != 0,
        meta: flags & 4 != 0,
        shift: flags & 8 != 0,
    }
}

fn number(value: &Json) -> Result<f32, Failure> {
    value.as_f64().map(|number| number as f32).ok_or((
        -32602,
        "Invalid parameters: a number is missing".to_string(),
    ))
}

fn validate_frame_id(params: &Json) -> Result<(), Failure> {
    if let Some(requested) = params["frameId"].as_str()
        && !requested.is_empty()
        && requested != frame_id()
    {
        return Err((
            -32000,
            format!("Frame with the given frameId '{requested}' is not found"),
        ));
    }
    Ok(())
}

fn parse_ax_node_id(value: &Json) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse::<u64>().ok()))
}

fn ax_target_raw(params: &Json) -> Option<u64> {
    parse_ax_node_id(&params["backendNodeId"]).or_else(|| parse_ax_node_id(&params["nodeId"]))
}

fn push_unique(list: &mut Vec<usize>, value: usize) {
    if !list.contains(&value) {
        list.push(value);
    }
}

fn collect_ax_subtree(
    snapshot: &AccessibilitySnapshot,
    index: usize,
    depth: usize,
    max_depth: Option<usize>,
    out: &mut Vec<Json>,
) {
    let descend = max_depth.is_none_or(|limit| depth < limit);
    out.push(ax_node_json(snapshot, index, descend));
    if descend {
        for child in snapshot.children_of(index) {
            collect_ax_subtree(snapshot, child, depth + 1, max_depth, out);
        }
    }
}

fn cdp_ax_role(role: &str, is_root: bool) -> &str {
    if is_root {
        return "RootWebArea";
    }
    match role {
        "document" => "RootWebArea",
        "text" | "static" => "StaticText",
        "img" => "image",
        other => other,
    }
}

fn ax_node_json(snapshot: &AccessibilitySnapshot, index: usize, include_children: bool) -> Json {
    let node = &snapshot.nodes[index];
    let is_root = index == 0;
    let role = cdp_ax_role(&node.role, is_root);
    let mut properties = Vec::new();
    if node.focusable {
        properties.push(json!({
            "name": "focusable",
            "value": { "type": "booleanOrUndefined", "value": true },
        }));
    }
    if node.focused {
        properties.push(json!({
            "name": "focused",
            "value": { "type": "booleanOrUndefined", "value": true },
        }));
    }
    if node.disabled {
        properties.push(json!({
            "name": "disabled",
            "value": { "type": "boolean", "value": true },
        }));
    }
    if node.read_only {
        properties.push(json!({
            "name": "readonly",
            "value": { "type": "boolean", "value": true },
        }));
    }
    if let Some(toggle) = node.toggle {
        let state = match toggle {
            Toggle::Off => "false",
            Toggle::On => "true",
            Toggle::Indeterminate => "mixed",
        };
        properties.push(json!({
            "name": "checked",
            "value": { "type": "tristate", "value": state },
        }));
    }
    if let Some(level) = node.heading_level {
        properties.push(json!({
            "name": "level",
            "value": { "type": "integer", "value": level },
        }));
    }
    if !node.read_only
        && (node.password || matches!(node.role.as_str(), "textbox" | "searchbox" | "spinbutton"))
    {
        properties.push(json!({
            "name": "editable",
            "value": { "type": "token", "value": "plaintext" },
        }));
    }

    let mut entry = json!({
        "nodeId": node.node.raw().to_string(),
        "ignored": !node.visible,
        "role": { "type": "role", "value": role },
        "name": { "type": "computedString", "value": node.name },
        "properties": properties,
        "backendDOMNodeId": node.node.raw(),
    });
    if !node.visible {
        entry["ignoredReasons"] = json!([{
            "name": "notRendered",
            "value": { "type": "boolean", "value": true },
        }]);
    }
    if let Some(value) = &node.value {
        entry["value"] = json!({ "type": "string", "value": value });
    }
    if let Some(parent) = node.parent {
        entry["parentId"] = json!(snapshot.nodes[parent].node.raw().to_string());
    }
    if include_children {
        let child_ids: Vec<String> = snapshot
            .children_of(index)
            .into_iter()
            .map(|child| snapshot.nodes[child].node.raw().to_string())
            .collect();
        entry["childIds"] = json!(child_ids);
    }
    if is_root {
        entry["frameId"] = json!(frame_id());
    }
    entry
}

fn key_from_code(code: &str, shift: bool) -> Option<String> {
    if let Some(letter) = code.strip_prefix("Key")
        && letter.len() == 1
        && letter.as_bytes()[0].is_ascii_uppercase()
    {
        let ch = if shift {
            letter.as_bytes()[0] as char
        } else {
            letter.as_bytes()[0].to_ascii_lowercase() as char
        };
        return Some(ch.to_string());
    }
    if let Some(digit) = code.strip_prefix("Digit")
        && digit.len() == 1
        && digit.as_bytes()[0].is_ascii_digit()
    {
        return Some(digit.to_string());
    }
    match code {
        "Enter" | "NumpadEnter" => Some("Enter".to_string()),
        "Tab" => Some("Tab".to_string()),
        "Backspace" => Some("Backspace".to_string()),
        "Escape" => Some("Escape".to_string()),
        "Space" => Some(" ".to_string()),
        "Delete" => Some("Delete".to_string()),
        "Insert" => Some("Insert".to_string()),
        "Home" => Some("Home".to_string()),
        "End" => Some("End".to_string()),
        "PageUp" => Some("PageUp".to_string()),
        "PageDown" => Some("PageDown".to_string()),
        "ArrowLeft" => Some("ArrowLeft".to_string()),
        "ArrowUp" => Some("ArrowUp".to_string()),
        "ArrowRight" => Some("ArrowRight".to_string()),
        "ArrowDown" => Some("ArrowDown".to_string()),
        "ShiftLeft" | "ShiftRight" => Some("Shift".to_string()),
        "ControlLeft" | "ControlRight" => Some("Control".to_string()),
        "AltLeft" | "AltRight" => Some("Alt".to_string()),
        "MetaLeft" | "MetaRight" => Some("Meta".to_string()),
        _ => None,
    }
}

fn key_from_vk(vk: u64, shift: bool) -> Option<String> {
    match vk {
        8 => Some("Backspace".to_string()),
        9 => Some("Tab".to_string()),
        13 => Some("Enter".to_string()),
        16 => Some("Shift".to_string()),
        17 => Some("Control".to_string()),
        18 => Some("Alt".to_string()),
        27 => Some("Escape".to_string()),
        32 => Some(" ".to_string()),
        33 => Some("PageUp".to_string()),
        34 => Some("PageDown".to_string()),
        35 => Some("End".to_string()),
        36 => Some("Home".to_string()),
        37 => Some("ArrowLeft".to_string()),
        38 => Some("ArrowUp".to_string()),
        39 => Some("ArrowRight".to_string()),
        40 => Some("ArrowDown".to_string()),
        45 => Some("Insert".to_string()),
        46 => Some("Delete".to_string()),
        48..=57 => Some(((vk as u8) as char).to_string()),
        65..=90 => {
            let byte = if shift { vk as u8 } else { (vk as u8) + 32 };
            Some((byte as char).to_string())
        }
        91..=93 => Some("Meta".to_string()),
        112..=123 => Some(format!("F{}", vk - 111)),
        _ => None,
    }
}

fn code_from_key(key: &str) -> Option<&'static str> {
    match key {
        "Enter" => Some("Enter"),
        "Tab" => Some("Tab"),
        "Backspace" => Some("Backspace"),
        "Escape" => Some("Escape"),
        " " => Some("Space"),
        "Delete" => Some("Delete"),
        "Insert" => Some("Insert"),
        "Home" => Some("Home"),
        "End" => Some("End"),
        "PageUp" => Some("PageUp"),
        "PageDown" => Some("PageDown"),
        "ArrowLeft" => Some("ArrowLeft"),
        "ArrowUp" => Some("ArrowUp"),
        "ArrowRight" => Some("ArrowRight"),
        "ArrowDown" => Some("ArrowDown"),
        _ => None,
    }
}
