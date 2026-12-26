// leaves a report on disk when the app panics, for the app to read at its next start

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// the newest reports are kept, so a crash on every start cannot fill the disk
const KEPT: usize = 20;

fn folder(identifier: &str) -> Option<PathBuf> {
    Some(crate::dirs::local_data()?.join(identifier).join("crashes"))
}

// the reports earlier runs left, oldest first; the app reads, sends and deletes them as it
// sees fit
pub fn reports(identifier: &str) -> Vec<PathBuf> {
    folder(identifier).map_or_else(Vec::new, |folder| reports_in(&folder))
}

fn reports_in(folder: &Path) -> Vec<PathBuf> {
    let mut reports: Vec<PathBuf> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "txt"))
        .collect();
    // a name starts with the time it was written
    reports.sort();
    reports
}

pub(crate) fn record(identifier: &str, version: Option<&str>) {
    if let Some(folder) = folder(identifier) {
        record_in(folder, version.unwrap_or("unknown").to_string());
    }
}

// a panic on any thread is written down before the hook that was there runs; one the engine
// recovers from is still a report, and a fault that is not a panic, such as an access
// violation, leaves none. an app with several processes calls it in each, with one folder
pub fn record_in(folder: PathBuf, version: String) {
    let earlier = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let milliseconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis());
        let thread = std::thread::current();
        let report = format!(
            "version: {version}\nsystem: {} {}\nthread: {}\n{panic}\n\n{}\n",
            std::env::consts::OS,
            std::env::consts::ARCH,
            thread.name().unwrap_or("unnamed"),
            std::backtrace::Backtrace::force_capture(),
        );
        if std::fs::create_dir_all(&folder).is_ok() {
            let name = format!("{milliseconds:014}-{}.txt", std::process::id());
            let _ = std::fs::write(folder.join(name), report);
            let reports = reports_in(&folder);
            for old in &reports[..reports.len().saturating_sub(KEPT)] {
                let _ = std::fs::remove_file(old);
            }
        }
        earlier(panic);
    }));
}

#[cfg(test)]
mod tests {
    use super::{KEPT, record_in, reports_in};

    const FOLDER: &str = "CERI_CRASH_TEST_FOLDER";

    // the hook belongs to a whole process, so the panic happens in a copy of this test
    #[test]
    fn a_panic_leaves_a_report_and_old_reports_are_dropped() {
        if let Some(folder) = std::env::var_os(FOLDER) {
            record_in(folder.into(), "1.2.3".to_string());
            panic!("the engine fell over");
        }
        let folder = std::env::temp_dir().join(format!("ceri-crash-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("report folder");
        for old in 0..KEPT + 3 {
            std::fs::write(folder.join(format!("{old:014}-1.txt")), "old").expect("old report");
        }
        let run = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "crash::tests::a_panic_leaves_a_report_and_old_reports_are_dropped",
            ])
            .env(FOLDER, &folder)
            .output()
            .expect("the copy should run");
        assert!(!run.status.success(), "the copy should have panicked");
        let reports = reports_in(&folder);
        assert_eq!(reports.len(), KEPT);
        let newest = std::fs::read_to_string(reports.last().expect("a report")).expect("readable");
        assert!(newest.starts_with("version: 1.2.3\nsystem: "), "{newest}");
        assert!(newest.contains("the engine fell over"), "{newest}");
        assert!(newest.contains("crash.rs"), "{newest}");
        std::fs::remove_dir_all(&folder).expect("clean up");
    }
}
