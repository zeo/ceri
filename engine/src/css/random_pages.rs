// what the tests that change pages at random share

use crate::navigation::{Browser, ResourceBundle};

pub(super) fn page(body: &str) -> Browser {
    let mut resources = ResourceBundle::default();
    // the text of a sheet stays as it was when script writes into it
    let reset = "body { margin: 0 } head, style { display: none !important }";
    let page = format!("<!doctype html><style>{reset}</style>{body}");
    resources
        .insert("/index.html", "text/html; charset=utf-8", page.into_bytes())
        .expect("the page should be accepted");
    let mut browser = Browser::new(resources);
    browser
        .navigate("https://app.ceri.invalid/")
        .expect("the page should load");
    browser
}

pub(super) struct Dice(pub(super) u64);

impl Dice {
    pub(super) fn below(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }

    pub(super) fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

pub(super) const STYLES: &str = "(() => {
    const seen = [];
    const read = (node, pseudo) => {
        const style = getComputedStyle(node, pseudo);
        const names = ['width', 'height', 'color', 'padding-left', 'content', 'display',
            'margin-left', 'margin-top', '--gap', 'container-type', 'animation-name', 'top'];
        seen.push((node.id || node.localName) + (pseudo || '') + ' '
            + names.map(name => style.getPropertyValue(name)).join('|'));
    };
    for (const node of document.querySelectorAll('html, body, main, main *')) {
        read(node); read(node, '::before'); read(node, '::after');
        if (node.shadowRoot) for (const inner of node.shadowRoot.querySelectorAll('u')) read(inner);
    }
    seen.push('moving ' + document.getAnimations().length);
    return seen.join('\\n');
})()";

pub(super) const BOXES: &str =
    "Array.from(document.querySelectorAll('body, main, main *'), node => {
    const { x, y, width, height } = node.getBoundingClientRect();
    return [node.id || node.localName, x, y, width, height].join(' ');
}).join('\\n')";

// looks at a new page, on a thread that keeps nothing of the others
pub(super) fn on_a_fresh_page<Seen: Send + 'static>(
    html: String,
    look: impl FnOnce(&mut Browser) -> Seen + Send + 'static,
) -> Seen {
    let looking = std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(move || look(&mut page(&html)));
    looking.unwrap().join().unwrap()
}
