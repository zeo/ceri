// what the tests that change pages at random share

use crate::navigation::{Browser, ResourceBundle};

pub(crate) fn page(body: &str) -> Browser {
    // the text of a sheet stays as it was when script writes into it
    let reset = "body { margin: 0 } head, style { display: none !important }";
    document(&format!("<!doctype html><style>{reset}</style>{body}"))
}

pub(crate) fn document(html: &str) -> Browser {
    let mut resources = ResourceBundle::default();
    let page = html.to_string();
    resources
        .insert("/index.html", "text/html; charset=utf-8", page.into_bytes())
        .expect("the page should be accepted");
    let mut browser = Browser::new(resources);
    browser
        .navigate("https://app.ceri.invalid/")
        .expect("the page should load");
    browser
}

pub(crate) struct Dice(pub(crate) u64);

impl Dice {
    pub(crate) fn below(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }

    pub(crate) fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

// the seeds to try, which the environment can move on and make more
pub(crate) fn seeds(most: u64) -> std::ops::Range<u64> {
    let given = |name: &str| std::env::var(name).ok().map(|n| n.parse::<u64>().unwrap());
    let first = given("CERI_SEED").unwrap_or(1);
    first..first + given("CERI_SEEDS").unwrap_or(most)
}

// what is computed for each element, and with them for the boxes made before and after it: those
// that nothing asked for are kept nowhere, so not every page may be looked at that closely
pub(crate) fn styles(boxes: bool) -> String {
    STYLES.replace("BOXES", if boxes { "true" } else { "false" })
}

const STYLES: &str = "(() => {
    const seen = [];
    const read = (node, pseudo) => {
        const style = getComputedStyle(node, pseudo);
        const names = ['width', 'height', 'color', 'padding-left', 'content', 'display',
            'margin-left', 'margin-top', '--gap', 'container-type', 'animation-name', 'top',
            'background-color', 'outline-color', 'direction', 'color-scheme'];
        seen.push((node.id || node.localName) + (pseudo || '') + ' '
            + names.map(name => style.getPropertyValue(name)).join('|'));
    };
    const look = (node) => {
        read(node);
        if (BOXES) { read(node, '::before'); read(node, '::after') }
        if (node.shadowRoot) node.shadowRoot.querySelectorAll('*').forEach(look);
    };
    document.querySelectorAll('html, body, main, main *').forEach(look);
    seen.push('moving ' + document.getAnimations().length);
    return seen.join('\\n');
})()";

pub(crate) const BOXES: &str =
    "Array.from(document.querySelectorAll('body, main, main *')).flatMap(function look(node) {
    const { x, y, width, height } = node.getBoundingClientRect();
    const inner = node.shadowRoot ? node.shadowRoot.querySelectorAll('*') : [];
    return [[node.id || node.localName, x, y, width, height].join(' '), ...Array.from(inner).flatMap(look)];
}).join('\\n')";

// looks at a new page, on a thread that keeps nothing of the others
pub(crate) fn on_a_fresh_page<Seen: Send + 'static>(
    html: String,
    look: impl FnOnce(&mut Browser) -> Seen + Send + 'static,
) -> Seen {
    let looking = std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(move || look(&mut page(&html)));
    looking.unwrap().join().unwrap()
}
