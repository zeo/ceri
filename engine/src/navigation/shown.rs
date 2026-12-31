// what a page or a frame shows of an answer: its markup, read in the encoding it is in, or for
// text, xml and pictures a page made to show them

use super::{AppUrl, Resource, escape_html, is_html, mime_essence};
use crate::encoding::{Encoding, declared_encoding, utf8_text};

#[derive(Clone, Debug, Default)]
pub(crate) struct PageText {
    pub(crate) html: String,
    pub(crate) encoding: Encoding,
    // the type of a document that is not html
    pub(crate) content_type: Option<Box<str>>,
    // whether the markup was made here, where the policy the answer came with has no say
    pub(crate) made: bool,
}

enum Kind {
    Html,
    Xml,
    Json,
    Text,
    Image,
}

fn kind(resource: &Resource) -> Option<Kind> {
    if is_html(resource) {
        return Some(Kind::Html);
    }
    let mime = mime_essence(resource.mime_type());
    Some(match mime.as_str() {
        "image/svg+xml" | "text/xml" | "application/xml" => Kind::Xml,
        "application/json" | "text/json" => Kind::Json,
        // kept in files, not read in a browser
        "text/csv" | "text/calendar" | "text/vcard" | "text/x-vcard" => return None,
        "application/x-ndjson" => Kind::Text,
        mime if mime.starts_with("image/") => Kind::Image,
        mime if mime.ends_with("+xml") => Kind::Xml,
        mime if mime.ends_with("+json") => Kind::Json,
        mime if mime.starts_with("text/") || super::is_javascript(resource) => Kind::Text,
        _ => return None,
    })
}

pub(crate) fn is_shown(resource: &Resource) -> bool {
    kind(resource).is_some()
}

// the encoding of a page's bytes: what its server says, what it says itself, then what is made
// of a page that does not say
pub(crate) fn page_encoding(
    bytes: &[u8],
    served: Option<Encoding>,
    fallback: Encoding,
) -> Encoding {
    served
        .or_else(|| declared_encoding(bytes))
        .unwrap_or(fallback)
}

// the source of a page in the encoding its content type or the page itself gives
pub fn source_text(body: &[u8], content_type: &str) -> String {
    let served = Encoding::of_type(content_type);
    page_encoding(body, served, Encoding::WINDOWS_1252)
        .decode(body)
        .0
}

// none for what no page shows
pub(crate) fn page_text(resource: Resource, url: &AppUrl, fallback: Encoding) -> Option<PageText> {
    let kind = kind(&resource)?;
    let content_type = mime_essence(resource.mime_type());
    let served = resource.charset();
    let bytes = resource.body();
    let (html, encoding, made) = match kind {
        Kind::Html => {
            let (html, encoding) = page_encoding(bytes, served, fallback).decode(bytes);
            return Some(PageText {
                html,
                encoding,
                ..PageText::default()
            });
        }
        Kind::Xml => {
            let (text, encoding) = page_encoding(bytes, served, Encoding::Utf8).decode(bytes);
            let (html, own) = crate::script::shown_xml(&text, &content_type);
            (html, encoding, !own)
        }
        Kind::Json => (
            plain_page(&utf8_text(resource.into_parts().1)),
            Encoding::Utf8,
            true,
        ),
        Kind::Text => {
            let (text, encoding) = served.unwrap_or(fallback).decode(bytes);
            (plain_page(&text), encoding, true)
        }
        Kind::Image => (image_page(&resource, url), Encoding::Utf8, true),
    };
    Some(PageText {
        html,
        encoding,
        content_type: Some(content_type.into()),
        made,
    })
}

fn plain_page(text: &str) -> String {
    // the parser drops a line break right after the tag
    format!(
        "<!DOCTYPE html><html><head><meta name=\"color-scheme\" content=\"light dark\"></head><body>\
         <pre style=\"word-wrap: break-word; white-space: pre-wrap;\">\n{}</pre></body></html>",
        escape_html(text)
    )
}

fn image_page(resource: &Resource, url: &AppUrl) -> String {
    let address = url.without_fragment();
    let name = address.path().rsplit('/').next().unwrap_or_default();
    let name = String::from_utf8_lossy(&crate::weburl::percent_decode(name)).into_owned();
    let title = match crate::image::decode_image(resource.body(), resource.mime_type()) {
        Ok(image) => {
            let size = format!("{}×{}", image.width, image.height);
            match name.is_empty() {
                true => size,
                false => format!("{name} ({size})"),
            }
        }
        Err(_) => name,
    };
    format!(
        "<!DOCTYPE html><html style=\"height: 100%\"><head><title>{}</title></head><body \
         style=\"margin: 0; height: 100%; display: flex; background-color: rgb(14, 14, 14)\"><img \
         style=\"margin: auto; max-width: 100%; max-height: 100%; background-color: hsl(0, 0%, \
         90%)\" src=\"{}\"></body></html>",
        escape_html(&title),
        escape_html(&address.to_string())
    )
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::source_text;

    type Answer = (&'static str, Vec<(&'static str, &'static str)>, Vec<u8>);

    struct Site {
        answers: Vec<Answer>,
        asked: RefCell<Vec<String>>,
    }

    impl ResourceProvider for Site {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            let url = request.url();
            let body = String::from_utf8_lossy(request.body());
            self.asked
                .borrow_mut()
                .push(format!("{url} {body}").trim_end().to_string());
            let address = format!("{}{}", url.host(), url.path());
            let known =
                (self.answers.iter()).find(|(path, ..)| *path == address || *path == url.path());
            let Some((_, headers, body)) = known else {
                return Ok(None);
            };
            let headers: BTreeMap<String, String> = (headers.iter())
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            let kind = headers.get("content-type").map_or("text/html", |kind| {
                kind.split(';').next().unwrap_or_default()
            });
            ResourceResponse::new(200, kind.to_string(), headers, body.clone()).map(Some)
        }
    }

    fn open(answers: Vec<Answer>) -> (Browser, Rc<Site>) {
        let site = Rc::new(Site {
            answers,
            asked: RefCell::default(),
        });
        let mut browser = Browser::with_resource_provider(ResourceBundle::default(), site.clone())
            .with_web_mode(true);
        browser.navigate("https://a.example/").expect("a page");
        for _ in 0..8 {
            browser.advance_time(10).expect("time passes");
        }
        (browser, site)
    }

    fn say(answers: Vec<Answer>) -> Vec<String> {
        open(answers).0.console_logs().to_vec()
    }

    fn typed(kind: &'static str) -> Vec<(&'static str, &'static str)> {
        vec![("content-type", kind)]
    }

    fn written(label: &str, text: &str) -> Vec<u8> {
        let encoding = crate::encoding::Encoding::for_label(label).expect("a label");
        encoding.encode(text, ("&#", ";"))
    }

    const SAY: &str = "<script>console.log(document.characterSet, document.contentType, \
                       document.body.firstChild.data.trim())</script>";

    #[test]
    fn pages_are_read_in_the_encoding_they_are_in() {
        for (kind, page, wanted) in [
            (
                "text/html; charset=Shift_JIS",
                written("sjis", &format!("<body>価格{SAY}")),
                "Shift_JIS text/html 価格",
            ),
            (
                "text/html",
                written(
                    "cp1251",
                    &format!("<meta charset=windows-1251><body>Вход{SAY}"),
                ),
                "windows-1251 text/html Вход",
            ),
            (
                "text/html; charset=utf-8",
                [&b"<body>a\xff\x80b"[..], SAY.as_bytes()].concat(),
                "UTF-8 text/html a\u{fffd}\u{fffd}b",
            ),
            (
                "text/html; charset=big5",
                format!("\u{feff}<body>é{SAY}").into_bytes(),
                "UTF-8 text/html é",
            ),
            (
                "text/html",
                format!("<body>é{SAY}").into_bytes(),
                "windows-1252 text/html Ã©",
            ),
        ] {
            assert_eq!(say(vec![("/", typed(kind), page)]), [wanted]);
        }
        let mut browser = Browser::with_resource_provider(
            ResourceBundle::default(),
            Rc::new(Site {
                answers: vec![(
                    "/",
                    typed("text/html"),
                    written("sjis", &format!("<body>価{SAY}")),
                )],
                asked: RefCell::default(),
            }),
        )
        .with_web_mode(true)
        .with_locale("ja-JP".to_string());
        browser.navigate("https://a.example/").unwrap();
        assert_eq!(browser.console_logs(), ["Shift_JIS text/html 価"]);
    }

    #[test]
    fn what_a_page_loads_is_read_in_its_encoding() {
        let logs = say(vec![
            (
                "/",
                typed("text/html; charset=windows-1251"),
                written(
                    "cp1251",
                    "<link rel=stylesheet href=/own.css><link rel=stylesheet href=/named.css>\
                     <body><i class=я></i><b class=я></b>\
                     <script>const show = (name) => (text) => console.log(name, text)</script>\
                     <script src=/own.js></script><script src=/told.js charset=sjis></script>\
                     <script src=/served.js charset=sjis></script>\
                     <script type=module src=/module.js></script>\
                     <iframe src=/frame></iframe><iframe src=https://b.example/frame></iframe>\
                     <iframe srcdoc='<p>'></iframe><script>\
                     addEventListener('load', () => {\
                     console.log(getComputedStyle(document.querySelector('i')).width,\
                     getComputedStyle(document.querySelector('b')).width);\
                     for (let at = 0; at < frames.length; at++) try {\
                     const frame = frames[at]; console.log(frame.document.characterSet, frame.document.body.textContent)\
                     } catch { console.log('closed') }\
                     const ask = new XMLHttpRequest();\
                     ask.open('GET', '/bytes', false);\
                     ask.overrideMimeType('text/plain; charset=x-user-defined'); ask.send();\
                     console.log([...ask.responseText].map((it) => it.charCodeAt(0) & 255).join());\
                     ask.open('GET', '/own.js', false); ask.overrideMimeType('text/plain');\
                     ask.send(); console.log(ask.responseText.includes('\\u{fffd}')) })</script>",
                ),
            ),
            (
                "/own.css",
                typed("text/css"),
                written("cp1251", "i { display: block } .я { width: 11px }"),
            ),
            (
                "/named.css",
                typed("text/css"),
                [
                    b"@charset \"koi8-r\"; ".to_vec(),
                    written("koi8-r", "b.я { display: block; width: 22px }"),
                ]
                .concat(),
            ),
            (
                "/own.js",
                typed("text/javascript"),
                written("cp1251", "show('own')('я')"),
            ),
            (
                "/told.js",
                typed("text/javascript"),
                written("sjis", "show('told')('価')"),
            ),
            (
                "/served.js",
                typed("text/javascript; charset=utf-8"),
                "show('served')('価')".into(),
            ),
            (
                "/module.js",
                typed("text/javascript; charset=sjis"),
                "console.log('module', 'я')".into(),
            ),
            (
                "a.example/frame",
                typed("text/html"),
                written("cp1251", "внутри"),
            ),
            (
                "b.example/frame",
                typed("text/html"),
                "<script></script>".into(),
            ),
            ("/bytes", typed("text/html"), vec![0, 128, 200, 255]),
        ]);
        assert_eq!(
            logs,
            [
                "own я",
                "told 価",
                "served 価",
                "module я",
                "11px 22px",
                "windows-1251 внутри",
                "closed",
                "UTF-8 ",
                "0,128,200,255",
                "true",
            ]
        );
    }

    #[test]
    fn queries_and_forms_go_out_in_the_encoding_of_the_page() {
        let page = "<body><a href='/find?q=я€#я'></a>\
                    <form action='/get'><input name=q value='я日'>\
                    <input type=hidden name=_charset_></form>\
                    <form action='/post' method=post accept-charset='x-none utf-8'>\
                    <input name=q value='я'></form><script>\
                    const link = document.querySelector('a');\
                    console.log(link.href, new URL('?q=я', location).href);\
                    fetch('/fetched?q=я'); new Image().src = '/pic?q=я'</script>";
        let answers = || {
            vec![(
                "/",
                typed("text/html; charset=windows-1251"),
                written("cp1251", page),
            )]
        };
        let (mut browser, site) = open(answers());
        assert_eq!(
            browser.console_logs(),
            ["https://a.example/find?q=%FF%88#%D1%8F https://a.example/?q=%D1%8F"]
        );
        let asked = site.asked.borrow().join("\n");
        assert!(asked.contains("/fetched?q=%D1%8F"), "{asked}");
        assert!(asked.contains("/pic?q=%FF"), "{asked}");
        for (script, wanted) in [
            (
                "document.querySelector('a').click()",
                "https://a.example/find?q=%FF%88#%D1%8F",
            ),
            (
                "document.forms[0].submit()",
                "https://a.example/get?q=%FF%26%2326085%3B&_charset_=windows-1251",
            ),
            (
                "document.forms[1].submit()",
                "https://a.example/post q=%D1%8F",
            ),
            ("location.href = '/set?я'", "https://a.example/set?%FF"),
        ] {
            let (mut browser, site) = open(answers());
            site.asked.borrow_mut().clear();
            let _ = browser.evaluate_script(script);
            for _ in 0..4 {
                let _ = browser.advance_time(10);
            }
            assert_eq!(
                site.asked.borrow().first().map(String::as_str),
                Some(wanted)
            );
        }
    }

    #[test]
    fn classic_scripts_run_under_most_types_and_modules_under_few() {
        let nosniff = |kind| {
            vec![
                ("content-type", kind),
                ("x-content-type-options", "NoSniff"),
            ]
        };
        let script = |text: &str| text.as_bytes().to_vec();
        let logs = say(vec![
            (
                "/",
                typed("text/html"),
                script(
                    "<script>onerror = null; const lost = (it) => console.log('lost', it.id)</script>\
                     <script src=/plain></script><script src=/html></script><script src=/json></script>\
                     <script src=/image id=image onerror=lost(this)></script>\
                     <script src=/csv id=csv onerror=lost(this)></script>\
                     <script src=/strict id=strict onerror=lost(this)></script>\
                     <script src=/strictjs></script>\
                     <script type=module src=/plain id=module onerror=lost(this)></script><script>\
                     const late = document.createElement('script'); late.src = '/late';\
                     document.head.append(late)</script>",
                ),
            ),
            (
                "/plain",
                typed("text/plain"),
                script("console.log('plain')"),
            ),
            ("/html", typed("text/html"), script("console.log('html')")),
            (
                "/json",
                typed("application/json"),
                script("console.log('json')"),
            ),
            ("/image", typed("image/gif"), script("console.log('no')")),
            ("/csv", typed("text/csv"), script("console.log('no')")),
            (
                "/strict",
                nosniff("text/plain"),
                script("console.log('no')"),
            ),
            (
                "/strictjs",
                nosniff("text/javascript"),
                script("console.log('js')"),
            ),
            ("/late", typed("text/plain"), script("console.log('late')")),
        ]);
        let mut said: Vec<&str> = (logs.iter())
            .map(String::as_str)
            .filter(|log| !log.contains("unsupported"))
            .collect();
        said.sort_unstable();
        assert_eq!(
            said,
            [
                "html",
                "js",
                "json",
                "late",
                "lost csv",
                "lost image",
                "lost module",
                "lost strict",
                "plain"
            ]
        );
    }

    #[test]
    fn only_old_pages_take_sheets_of_other_types() {
        let page = |doctype: &str| {
            format!(
                "{doctype}<link rel=stylesheet href=/own><link rel=stylesheet href=/strict>\
                 <link rel=stylesheet href=https://b.example/far>\
                 <link rel=stylesheet href='data:text/css,b{{width:14px}}'>\
                 <link rel=stylesheet href='data:text/css;base64,dXtoZWlnaHQ6MTVweH0='>\
                 <style>b {{ display: block }}</style><b></b><script>addEventListener('load', () =>\
                 console.log(['height', 'minHeight', 'maxHeight', 'width'].map((it) =>\
                 getComputedStyle(document.querySelector('b'))[it]).join()))</script>"
            )
        };
        for (doctype, wanted) in [
            ("", "11px,0px,none,14px"),
            ("<!doctype html>", "0px,0px,none,14px"),
        ] {
            let logs = say(vec![
                ("/", typed("text/html"), page(doctype).into()),
                ("/own", typed("text/plain"), "b { height: 11px }".into()),
                (
                    "/strict",
                    vec![
                        ("content-type", "text/plain"),
                        ("x-content-type-options", "nosniff"),
                    ],
                    "b { min-height: 12px }".into(),
                ),
                ("/far", typed("text/plain"), "b { max-height: 13px }".into()),
            ]);
            assert_eq!(logs.last().map(String::as_str), Some(wanted), "{logs:?}");
        }
    }

    #[test]
    fn answers_that_are_not_html_are_shown() {
        let png = crate::png::encode_png(30, 20, 3, &[9; 30 * 20 * 3]);
        let read = "const page = frames[0].document; const at = page.querySelector('img');\
                    console.log(page.contentType, page.title || page.body.innerText.trim(),\
                    at ? [at.src, at.width, at.height].join() : '')";
        for (kind, body, wanted) in [
            ("text/plain", b"\na <b>\nc".to_vec(), "text/plain a <b>\nc "),
            (
                "application/json",
                "{\"a\": \"é\"}".into(),
                "application/json {\"a\": \"é\"} ",
            ),
            (
                "text/javascript",
                b"let a".to_vec(),
                "text/javascript let a ",
            ),
            (
                "image/png",
                png,
                "image/png kind (30×20) https://a.example/kind,30,20",
            ),
            (
                "application/xhtml+xml",
                b"<html xmlns='http://www.w3.org/1999/xhtml'><head><title/></head><body><p/>x</body></html>"
                    .to_vec(),
                "application/xhtml+xml x ",
            ),
        ] {
            let page = format!(
                "<iframe src=/kind></iframe><script>addEventListener('load', () => {{ {read} }})</script>"
            );
            let logs = say(vec![
                ("/", typed("text/html"), page.into()),
                (
                    "/kind",
                    vec![
                        ("content-type", kind),
                        ("content-security-policy", "default-src 'none'"),
                    ],
                    body.clone(),
                ),
            ]);
            assert_eq!(logs.join("\n"), wanted);
            let (browser, _) = open(vec![("/", typed(kind), body)]);
            assert!(browser.last_navigation_failure().is_none(), "{kind}");
        }
        let (mut browser, _) = open(vec![(
            "/",
            typed("application/xml"),
            b"<n a='1&lt;'><!-- c --><to>You</to><e/></n>".to_vec(),
        )]);
        let shown = browser
            .evaluate_script("document.querySelector('main').textContent")
            .expect("a tree");
        assert_eq!(shown, "<n a=\"1&lt;\"><!-- c --><to>You</to><e/></n>");
        let (mut browser, _) = open(vec![(
            "/",
            typed("image/svg+xml"),
            b"<svg xmlns='http://www.w3.org/2000/svg' width='80' height='50'/>".to_vec(),
        )]);
        browser
            .evaluate_script(
                "const box = document.querySelector('svg').getBoundingClientRect();\
                 console.log(box.x, box.y, box.width, box.height)",
            )
            .expect("a drawing");
        assert_eq!(browser.console_logs(), ["0 0 80 50"]);
        let (browser, _) = open(vec![("/", typed("application/zip"), b"PK".to_vec())]);
        assert!(browser.last_navigation_failure().is_some());
    }

    #[test]
    fn modules_import_from_addresses_that_hold_them() {
        let logs = say(vec![(
            "/",
            typed("text/html"),
            b"<script type=importmap>{\"imports\": {\"x\": \"data:text/javascript,export default 1\"}}</script>\
              <script type=module>import one from 'x';\
              import two from 'data:text/javascript,export default 2';\
              import data from 'data:application/json,[3]' with { type: 'json' };\
              const held = (text) => URL.createObjectURL(new Blob([text], { type: 'text/javascript' }));\
              const inner = held('export const four = 4');\
              const outer = await import(held(`export * from '${inner}'`));\
              const again = await import('data:application/json,[5]', { with: { type: 'json' } });\
              console.log(one, two, data[0], outer.four, again.default[0]);\
              await import('data:text/plain,1').catch((error) => console.log(error.message));\
              </script>"
                .to_vec(),
        )]);
        assert_eq!(
            logs,
            [
                "1 2 3 4 5",
                "a data: module has unsupported MIME type text/plain"
            ]
        );
    }

    #[test]
    fn header_values_may_hold_tabs() {
        let headers = |value: &str| BTreeMap::from([("Link".to_string(), value.to_string())]);
        let kept = normalize_headers(headers(" <https://a.example\t>; rel=preconnect\t")).unwrap();
        assert_eq!(kept["link"], "<https://a.example\t>; rel=preconnect");
        for refused in ["a\nb", "a\rb", "a\0b"] {
            assert!(normalize_headers(headers(refused)).is_err());
        }
    }

    #[test]
    fn a_source_is_read_as_its_page_is() {
        let page = written("cp1251", "<meta charset=cp1251>я");
        assert_eq!(source_text(&page, "text/html"), "<meta charset=cp1251>я");
        assert_eq!(source_text(b"\x89\xbf", "text/html; charset=sjis"), "価");
    }
}
