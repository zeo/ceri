// the menu of a closed select, laid out as a document of its own and drawn over a copy of the
// finished frame, so the page can neither measure it nor be hit through it

use super::{Browser, NavigationError, script_error};
use crate::css::Stylesheet;
use crate::dom::{Document, NodeId};
use crate::layout::{Rect, Size};
use crate::paint::Canvas;
use crate::script::{Choices, KeyModifiers};

const MOST_ROWS: usize = 20;
const BORDER: f32 = 1.0;
const BAR: f32 = 10.0;
const LOOK: &str = "
* { box-sizing: border-box }
body { margin: 0 }
#menu { border: 1px solid #767676; overflow: hidden; width: 100% }
#menu.measured { position: absolute; width: max-content }
.row { padding: 1px 4px; overflow: hidden; white-space: pre; text-overflow: ellipsis }
.grouped { padding-left: 20px }
.label { font-weight: bold }
#menu .chosen { background: highlight !important; color: highlighttext !important }
#bar { position: absolute; right: 2px; width: 7px; border-radius: 4px; background: #8b8b8b }
";

pub(super) struct Menu {
    select: NodeId,
    choices: Choices,
    // the height of a row and the width of the widest
    row: Size,
    // where it is drawn, in the page's own pixels
    area: Rect,
    first: usize,
    shown: usize,
    highlighted: Option<usize>,
    // the row keys have moved to, which stays chosen however the menu closes
    stepped: Option<usize>,
    wheeled: f32,
    // whether its select has had the focus, whose loss closes it
    focused: bool,
}

impl Menu {
    // takes new rows on, staying at the options it was at
    fn update(&mut self, choices: Choices, window: Size) {
        let moved = |row: Option<usize>| {
            let option = self.choices.rows.get(row?)?.option;
            choices.rows.iter().position(|row| row.option == option)
        };
        (self.highlighted, self.stepped) = (moved(self.highlighted), moved(self.stepped));
        self.choices = choices;
        self.measure(window);
    }

    fn can_choose(&self, row: usize) -> bool {
        self.choices.rows.get(row).is_some_and(|row| !row.disabled)
    }

    fn row_at(&self, x: f32, y: f32) -> Option<usize> {
        let (x, y) = (x - self.area.x - BORDER, y - self.area.y - BORDER);
        let inside = x >= 0.0 && x < self.area.width - 2.0 * BORDER && y >= 0.0;
        let line = (y / self.row.height) as usize;
        (inside && line < self.shown).then_some(self.first + line)
    }

    fn scroll_to(&mut self, first: usize) {
        self.first = first.min(self.choices.rows.len().saturating_sub(self.shown));
    }

    fn reveal(&mut self, row: usize) {
        let last = (row + 1).saturating_sub(self.shown);
        self.scroll_to(self.first.clamp(last, row.max(last)));
    }

    // below the select, or above it where there is more room, and never past the window
    fn place(&mut self, select: Rect, window: Size) {
        let rows = self.choices.rows.len().max(1);
        let below = window.height - select.y - select.height;
        let wanted = rows.min(MOST_ROWS) as f32 * self.row.height + 2.0 * BORDER;
        let down = wanted <= below || below >= select.y;
        let room = if down { below } else { select.y } - 2.0 * BORDER;
        self.shown = ((room / self.row.height) as usize).clamp(1, rows.min(MOST_ROWS));
        let height = self.shown as f32 * self.row.height + 2.0 * BORDER;
        let bar = if rows > self.shown { BAR } else { 0.0 };
        let width = select.width.max(self.row.width + bar).min(window.width);
        self.area = Rect {
            x: select.x.min(window.width - width).max(0.0),
            y: if down {
                select.y + select.height
            } else {
                select.y - height
            },
            width,
            height,
        };
        self.scroll_to(self.first);
    }

    fn markup(&self, rows: std::ops::Range<usize>, measured: bool) -> String {
        let escaped = |text: &str| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('"', "&quot;")
        };
        let mut markup = format!(
            "<div id=\"menu\" class=\"{}\" style=\"{}\">",
            if measured { "measured" } else { "" },
            escaped(&self.choices.style),
        );
        for at in rows {
            let row = &self.choices.rows[at];
            let classes = [
                ("grouped", row.grouped),
                ("label", row.option.is_none()),
                ("chosen", self.highlighted == Some(at)),
            ];
            markup.push_str("<div class=\"row");
            for (class, _) in classes.iter().filter(|(_, applies)| *applies) {
                markup.push(' ');
                markup.push_str(class);
            }
            let height = match measured {
                true => String::new(),
                false => format!("height: {}px;", self.row.height),
            };
            markup.push_str(&format!("\" style=\"{height}{}\">", escaped(&row.style)));
            // an empty label keeps its row as tall as the rest
            markup.push_str(match row.label.as_str() {
                "" => "\u{a0}",
                _ => "",
            });
            markup.push_str(&escaped(&row.label));
            markup.push_str("</div>");
        }
        let total = self.choices.rows.len();
        if !measured && total > self.shown {
            let track = self.area.height - 2.0 * BORDER - 4.0;
            let thumb = (track * self.shown as f32 / total as f32).max(16.0);
            let travel = self.first as f32 / (total - self.shown) as f32;
            let top = BORDER + 2.0 + (track - thumb) * travel;
            markup.push_str(&format!(
                "<div id=\"bar\" style=\"top: {top}px; height: {thumb}px\"></div>"
            ));
        }
        markup.push_str("</div>");
        markup
    }

    fn lay_out(&self, rows: std::ops::Range<usize>, measured: bool, size: Size) -> MenuLayout {
        let document = Document::parse(&self.markup(rows, measured))
            .expect("the menu's own markup should parse");
        let (stylesheet, _) = Stylesheet::parse_recovering(LOOK);
        let layout = crate::layout::layout(&document, &stylesheet, size);
        MenuLayout { document, layout }
    }

    fn measure(&mut self, window: Size) {
        let rows = self.choices.rows.len();
        let MenuLayout { document, layout } = self.lay_out(0..rows, true, window);
        let menu = document
            .find_element_by_id("menu")
            .and_then(|menu| layout.find_node_boxes(menu).first().copied());
        let Some(menu) = menu else {
            return;
        };
        self.row = Size {
            width: menu.rect.width.ceil(),
            height: ((menu.rect.height - 2.0 * BORDER) / rows.max(1) as f32)
                .ceil()
                .max(1.0),
        };
    }

    // the frame with the menu over it
    pub(super) fn drawn_over(&self, frame: &Canvas, scale: f32) -> Canvas {
        let size = Size {
            width: self.area.width,
            height: self.area.height,
        };
        let shown = self.first..(self.first + self.shown).min(self.choices.rows.len());
        let menu = self.lay_out(shown, false, size);
        let menu = crate::paint::paint_with_canvases(&menu.layout, &[], scale, false);
        frame.stamped(&menu, self.area.x, self.area.y)
    }
}

struct MenuLayout {
    document: Document,
    layout: crate::layout::LayoutDocument,
}

impl Browser {
    fn menu_mut(&mut self) -> Option<&mut Menu> {
        self.page.as_mut()?.menu.as_mut()
    }

    pub(crate) fn menu_is_open(&self) -> bool {
        self.page.as_ref().is_some_and(|page| page.menu.is_some())
    }

    // opens the menu a key, a press or script asked for, and keeps an open one to what its
    // select now holds and where it stands; whether any of that calls for a frame
    pub(crate) fn settle_menu(&mut self) -> Result<bool, NavigationError> {
        let window = self.effective_viewport_metrics();
        let Some(page) = self.page.as_mut() else {
            return Ok(false);
        };
        let asked = page.runtime.take_asked_menu();
        let Some(select) = asked.or(page.menu.as_ref().map(|menu| menu.select)) else {
            return Ok(false);
        };
        let choices = page.runtime.choices(select);
        let size = Size {
            width: self.viewport.width,
            height: self.viewport.height,
        };
        let select_box = self
            .layout(size)?
            .find_node_boxes(select)
            .first()
            .map(|found| found.client);
        let window = Size {
            width: window.width,
            height: window.height,
        };
        let in_view = |found: &Rect| {
            found.y < window.height
                && found.y + found.height > 0.0
                && found.x < window.width
                && found.x + found.width > 0.0
        };
        let _fonts = crate::font::use_fonts(
            self.fonts.clone(),
            self.effective_dpr(self.viewport.device_pixel_ratio),
        );
        let Some(page) = self.page.as_mut() else {
            return Ok(false);
        };
        let focused = page.runtime.active_element() == Some(select);
        let blurred = page
            .menu
            .as_ref()
            .is_some_and(|menu| menu.focused && !focused);
        let (Some(choices), Some(select_box), false) =
            (choices, select_box.filter(in_view), blurred)
        else {
            let open = page.menu.is_some();
            self.close_menu(None)?;
            return Ok(open);
        };
        let mut kept = page.menu.take().filter(|menu| menu.select == select);
        let opened = kept.is_none();
        let mut changed = opened;
        if let Some(menu) = kept.as_mut().filter(|menu| menu.choices != choices) {
            menu.update(choices.clone(), window);
            changed = true;
        }
        let mut menu = kept.unwrap_or_else(|| {
            let mut menu = Menu {
                select,
                highlighted: choices.rows.iter().position(|row| row.selected),
                choices,
                row: Size::default(),
                area: Rect::default(),
                first: 0,
                shown: 1,
                stepped: None,
                wheeled: 0.0,
                focused,
            };
            menu.measure(window);
            menu
        });
        let before = menu.area;
        menu.place(select_box, window);
        if opened && let Some(row) = menu.highlighted {
            menu.reveal(row);
        }
        menu.focused |= focused;
        changed |= menu.area != before;
        page.menu = Some(menu);
        Ok(changed)
    }

    // closes the menu with the choice its keys have made, or with a row the user picked
    fn close_menu(&mut self, picked: Option<usize>) -> Result<(), NavigationError> {
        let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
        let Some(menu) = page.menu.take() else {
            return Ok(());
        };
        let option = picked
            .or(menu.stepped)
            .and_then(|row| menu.choices.rows.get(row)?.option);
        page.runtime
            .choose_option(menu.select, option, picked.is_some())
            .map_err(script_error)?;
        self.process_pending_navigation()?;
        Ok(())
    }

    // whether the window lost the focus or changed under the menu, which closes it
    pub(crate) fn dismiss_menu(&mut self) -> Result<(), NavigationError> {
        self.close_menu(None)
    }

    // a press that isn't on the menu closes it and goes on to the page
    pub(crate) fn press_menu(&mut self, x: f32, y: f32) -> Result<bool, NavigationError> {
        if self.point_menu(x, y) {
            return Ok(true);
        }
        let select = self.menu_mut().map(|menu| menu.select);
        self.close_menu(None)?;
        if let (Some(page), Some(select)) = (self.page.as_mut(), select) {
            page.runtime.note_menu_closed(select);
        }
        Ok(false)
    }

    // whether a point is on the menu, whose row under it lights up
    pub(crate) fn point_menu(&mut self, x: f32, y: f32) -> bool {
        let (x, y) = self.unzoom_point(x, y);
        let Some(menu) = self.menu_mut() else {
            return false;
        };
        if !menu.area.contains(x, y) {
            return false;
        }
        if let Some(row) = menu.row_at(x, y).filter(|&row| menu.can_choose(row)) {
            menu.highlighted = Some(row);
        }
        true
    }

    // a release on the menu picks the row under it; a press held since it opened the menu ends
    // for the page too, on the select it began at
    pub(crate) fn release_on_menu(
        &mut self,
        x: f32,
        y: f32,
        held: bool,
    ) -> Result<bool, NavigationError> {
        if !self.point_menu(x, y) {
            return Ok(false);
        }
        if held && let Some(select) = self.menu_mut().map(|menu| menu.select) {
            self.set_pointer_button(0, false);
            let page = self.page.as_mut().ok_or(NavigationError::NoPage)?;
            page.runtime
                .dispatch_pointer_event(select, "pointerup")
                .map_err(script_error)?;
        }
        let (x, y) = self.unzoom_point(x, y);
        let picked = self.menu_mut().and_then(|menu| {
            let row = menu.row_at(x, y)?;
            menu.can_choose(row).then_some(row)
        });
        if picked.is_some() {
            self.close_menu(picked)?;
        }
        Ok(true)
    }

    pub(crate) fn scroll_menu(&mut self, x: f32, y: f32, delta: f32) -> bool {
        if !self.point_menu(x, y) {
            return false;
        }
        if let Some(menu) = self.menu_mut() {
            menu.wheeled += if delta.is_finite() { delta } else { 0.0 };
            let rows = (menu.wheeled / menu.row.height).trunc();
            menu.wheeled -= rows * menu.row.height;
            menu.scroll_to(menu.first.saturating_add_signed(rows as isize));
        }
        true
    }

    pub(crate) fn press_menu_key(
        &mut self,
        key: &str,
        modifiers: KeyModifiers,
    ) -> Result<(), NavigationError> {
        let vertical = matches!(key, "ArrowUp" | "ArrowDown");
        if key == "Escape" || (modifiers.alt && vertical) {
            return self.close_menu(None);
        }
        let Some(page) = self.page.as_mut() else {
            return Ok(());
        };
        let Some(menu) = page.menu.as_mut() else {
            return Ok(());
        };
        if matches!(key, "Enter" | "Tab") {
            let picked = menu.highlighted;
            return self.close_menu(picked);
        }
        if modifiers.alt || modifiers.control || modifiers.meta {
            return Ok(());
        }
        let at = menu.highlighted;
        let rows = menu.shown.saturating_sub(1).max(1);
        let target = page
            .runtime
            .step_choice(menu.select, key, &menu.choices, at, rows);
        if let Some(row) = target {
            menu.highlighted = Some(row);
            menu.stepped = Some(row);
            menu.reveal(row);
        }
        Ok(())
    }
}
