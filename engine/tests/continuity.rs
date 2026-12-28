use ceri_engine::{Browser, HostRuntimeInfo, NavigationStatus, ResourceBundle, Size};
use std::path::{Path, PathBuf};

fn continuity_resources(root: &Path) -> ResourceBundle {
    let mut resources = ResourceBundle::default();
    for (path, mime_type) in [
        ("/web/index.html", "text/html; charset=utf-8"),
        ("/web/styles.css", "text/css; charset=utf-8"),
        ("/web/favicon.png", "image/png"),
        ("/web/main.js", "text/javascript; charset=utf-8"),
        ("/web/recovery.json", "application/json"),
        ("/sdk/index.js", "text/javascript; charset=utf-8"),
    ] {
        let body =
            std::fs::read(root.join(path.trim_start_matches('/'))).expect("continuity resource");
        resources
            .insert(path, mime_type, body)
            .expect("continuity resource path");
    }
    resources
}

fn continuity_browser(root: &Path, host_runtime_info: Option<HostRuntimeInfo>) -> Browser {
    let browser = Browser::new(continuity_resources(root));
    match host_runtime_info {
        Some(info) => browser.with_host_runtime_info(info),
        None => browser,
    }
}

#[test]
fn loads_the_packaged_continuity_page_without_a_recovery_document() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repository root")
        .to_path_buf();
    let mut browser = continuity_browser(
        &root,
        Some(HostRuntimeInfo::new("ceri-lab", "ready", "lab-session")),
    );
    assert_eq!(
        browser
            .navigate("https://app.ceri.invalid/web/index.html")
            .expect("continuity navigation"),
        NavigationStatus::Loaded
    );

    let document = browser.document().expect("continuity document");
    assert!(document.borrow().find_element_by_id("recovery").is_none());

    let score = document
        .borrow()
        .find_element_by_id("score")
        .expect("score output");
    assert_eq!(
        document.borrow().element_text_content(score).as_deref(),
        Some("4 / 4")
    );

    for name in ["module", "storage", "asset", "runtime"] {
        let path = document
            .borrow()
            .find_element_by_selector(&format!("[data-check=\"{name}\"]"))
            .expect("continuity check");
        assert_eq!(
            document
                .borrow()
                .attribute(path, "data-state")
                .map(str::to_string),
            Some("pass".to_string())
        );
    }

    let runtime = document
        .borrow()
        .find_element_by_selector("[data-check=\"runtime\"]")
        .expect("runtime check");
    let runtime_detail = document
        .borrow()
        .find_element_by_selector_within(runtime, ".check__detail")
        .expect("runtime detail");
    assert_eq!(
        document
            .borrow()
            .element_text_content(runtime_detail)
            .as_deref(),
        Some("Session lab-sess is ready")
    );
    let runtime_line = document
        .borrow()
        .find_element_by_id("runtime-line")
        .expect("runtime line");
    assert_eq!(
        document
            .borrow()
            .element_text_content(runtime_line)
            .as_deref(),
        Some("ceri-lab")
    );

    let root = document
        .borrow()
        .document_element()
        .expect("document element");
    assert_eq!(
        document
            .borrow()
            .attribute(root, "data-outcome")
            .map(str::to_string),
        Some("ready".to_string())
    );
}

#[test]
fn explains_how_to_connect_when_the_desktop_host_is_absent() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repository root")
        .to_path_buf();
    let mut browser = continuity_browser(&root, None);
    assert_eq!(
        browser
            .navigate("https://app.ceri.invalid/web/index.html")
            .expect("continuity navigation"),
        NavigationStatus::Loaded
    );

    let document = browser.document().expect("continuity document");
    let score = document
        .borrow()
        .find_element_by_id("score")
        .expect("score output");
    assert_eq!(
        document.borrow().element_text_content(score).as_deref(),
        Some("3 / 4")
    );
    let runtime = document
        .borrow()
        .find_element_by_selector("[data-check=\"runtime\"]")
        .expect("runtime check");
    assert_eq!(
        document
            .borrow()
            .attribute(runtime, "data-state")
            .map(str::to_string),
        Some("fail".to_string())
    );
    let runtime_detail = document
        .borrow()
        .find_element_by_selector_within(runtime, ".check__detail")
        .expect("runtime detail");
    assert_eq!(
        document
            .borrow()
            .element_text_content(runtime_detail)
            .as_deref(),
        Some("Open this page in the Ceri desktop app.")
    );
}

#[test]
fn the_check_report_fits_the_window_and_runs_again_after_a_failed_check() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut browser = continuity_browser(
        root,
        Some(HostRuntimeInfo::new("Ceri", "degraded", "test-session")),
    );
    let desktop = Size {
        width: 1120.0,
        height: 720.0,
    };
    browser.set_viewport(desktop, 1.0);
    browser
        .navigate("https://app.ceri.invalid/web/index.html")
        .unwrap();
    let state = r#"[
        document.documentElement.dataset.outcome,
        document.querySelector('#score').textContent,
        document.querySelector('[data-check="runtime"]').dataset.state,
        document.querySelector('[data-check="storage"] .check__detail').textContent,
        document.querySelector('#run-check').disabled
    ].join('|')"#;
    assert_eq!(
        browser.evaluate_script(state).unwrap(),
        "attention|3 / 4|fail|Saved and verified run 1|false"
    );
    let bounds = r#"[
        document.documentElement.scrollWidth <= innerWidth,
        document.querySelector('header').getBoundingClientRect().top >= 0,
        document.querySelector('#run-check').getBoundingClientRect().bottom <= innerHeight,
        document.querySelector('#score').getClientRects().length === 1,
    ].every(Boolean)"#;
    assert_eq!(browser.evaluate_script(bounds).unwrap(), "true");
    browser.set_viewport(
        Size {
            width: 320.0,
            height: 800.0,
        },
        1.0,
    );
    browser
        .evaluate_script("document.querySelector('#run-check').click()")
        .unwrap();
    browser.pump().unwrap();
    assert_eq!(
        browser.evaluate_script(state).unwrap(),
        "attention|3 / 4|fail|Saved and verified run 2|false"
    );
    assert_eq!(browser.evaluate_script(bounds).unwrap(), "true");
}
