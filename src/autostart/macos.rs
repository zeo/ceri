use super::Autostart;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

fn entry(autostart: &Autostart) -> Result<PathBuf, String> {
    std::env::home_dir()
        .map(|home| {
            home.join("Library/LaunchAgents")
                .join(format!("{}.plist", autostart.identifier))
        })
        .ok_or_else(|| "no home folder: HOME is not set".to_string())
}

// launchd reads the folder at the next login, so nothing starts now
pub(super) fn enable(autostart: &Autostart, program: &Path) -> Result<(), String> {
    enable_at(&entry(autostart)?, autostart, program)
}

pub(super) fn enable_at(entry: &Path, autostart: &Autostart, program: &Path) -> Result<(), String> {
    let agent = launch_agent(autostart, program)?;
    entry
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(entry, agent))
        .map_err(|error| format!("could not write {}: {error}", entry.display()))
}

pub(super) fn disable(autostart: &Autostart) -> Result<(), String> {
    disable_at(&entry(autostart)?)
}

pub(super) fn disable_at(entry: &Path) -> Result<(), String> {
    match std::fs::remove_file(entry) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(format!("could not remove {}: {error}", entry.display()))
        }
        _ => Ok(()),
    }
}

pub(super) fn is_enabled(autostart: &Autostart) -> Result<bool, String> {
    let entry = entry(autostart)?;
    entry
        .try_exists()
        .map_err(|error| format!("could not read {}: {error}", entry.display()))
}

pub(super) fn launch_agent(autostart: &Autostart, program: &Path) -> Result<String, String> {
    let mut arguments = String::new();
    for argument in std::iter::once(program.as_os_str()).chain(
        autostart
            .arguments
            .iter()
            .map(|argument| argument.as_os_str()),
    ) {
        let argument = argument.to_string_lossy();
        // xml has no way to write the other control characters
        if argument
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
        {
            return Err(format!("{argument:?} cannot be a login argument"));
        }
        arguments.push_str(&format!("        <string>{}</string>\n", escape(&argument)));
    }
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n    <key>Label</key>\n    <string>{}</string>\n\
    <key>ProgramArguments</key>\n    <array>\n{arguments}    </array>\n\
    <key>RunAtLoad</key>\n    <true/>\n    <key>ProcessType</key>\n    <string>Interactive</string>\n\
</dict>\n</plist>\n",
        escape(&autostart.identifier)
    ))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\r', "&#13;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_agent_reads_back_with_the_same_arguments_and_comes_off() {
        let dir = std::env::temp_dir().join(format!("ceri-launch-agent-{}", std::process::id()));
        let entry = dir.join("LaunchAgents/dev.ceri.app.plist");
        let given = ["--tray", "a & b <c>", "", "two\nlines"];
        let autostart = Autostart::new("dev.ceri.app", "Ceri App").arguments(given);
        let program = Path::new("/Applications/Ceri App.app/Contents/MacOS/ceri");
        enable_at(&entry, &autostart, program).expect("enables");
        let extract = |key: &str| {
            let output = std::process::Command::new("/usr/bin/plutil")
                .args(["-extract", key, "raw", "-n", "-o", "-"])
                .arg(&entry)
                .output()
                .expect("plutil runs");
            assert!(output.status.success(), "{key}");
            String::from_utf8(output.stdout).expect("utf-8")
        };
        assert_eq!(extract("Label"), "dev.ceri.app");
        assert_eq!(extract("RunAtLoad"), "true");
        assert_eq!(extract("ProgramArguments"), "5");
        assert_eq!(Path::new(&extract("ProgramArguments.0")), program);
        for (index, argument) in given.iter().enumerate() {
            assert_eq!(
                extract(&format!("ProgramArguments.{}", index + 1)),
                *argument
            );
        }
        disable_at(&entry).expect("disables");
        disable_at(&entry).expect("disabling twice is fine");
        assert!(!entry.exists());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(launch_agent(&autostart.arguments(["\u{1}"]), program).is_err());
    }
}
