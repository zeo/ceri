// commands a page invokes on its host, events passed between them, and the allowlist that
// decides which window and origin may call what

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;

// wakes a sleeping thread that has new work, callable from any thread
pub type Waker = Arc<dyn Fn() + Send + Sync>;

// a command a page invoked, with its arguments as JSON text, or the raw bytes of an
// ArrayBuffer or typed array as its body with null arguments, and the headers it named
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandCall {
    pub window: String,
    pub origin: String,
    pub command: String,
    pub payload: String,
    pub body: Option<Vec<u8>>,
    pub headers: Vec<(String, String)>,
}

impl CommandCall {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

// why a command failed; the page sees the code and message on a CeriBridgeError
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandError {
    pub code: String,
    pub message: String,
}

impl CommandError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new("failed", message)
    }

    pub fn unknown(command: &str) -> Self {
        Self::new("unknown-command", format!("no command named {command}"))
    }
}

// a handler's own error message, the way a Tauri command rejects with its error string
impl From<String> for CommandError {
    fn from(message: String) -> Self {
        Self::failed(message)
    }
}

impl From<&str> for CommandError {
    fn from(message: &str) -> Self {
        Self::failed(message)
    }
}

// a call's id and its answer
pub type CommandResult = (u64, Result<String, CommandError>);

pub(crate) const STORAGE_QUEUE_BYTES: usize = 64 * 1024 * 1024;

// answers one call with JSON text, at once or later from another thread
pub struct CommandReply {
    id: u64,
    sender: Sender<CommandResult>,
    waker: Option<Waker>,
    pub(crate) storage_bytes: Option<Arc<AtomicUsize>>,
}

impl CommandReply {
    pub fn new(id: u64, sender: Sender<CommandResult>) -> Self {
        Self {
            id,
            sender,
            waker: None,
            storage_bytes: None,
        }
    }

    // wakes the engine thread once the answer is sent
    pub(crate) fn with_waker(mut self, waker: Option<Waker>) -> Self {
        self.waker = waker;
        self
    }

    pub fn send(self, mut result: Result<String, CommandError>) {
        // a frozen page can accumulate large reads even from tiny requests
        if let (Some(bytes), Ok(text)) = (&self.storage_bytes, &result)
            && bytes
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n + text.len() <= STORAGE_QUEUE_BYTES).then_some(n + text.len())
                })
                .is_err()
        {
            result = Err(CommandError::failed(
                "Extension storage response queue full",
            ));
        }
        // a page that navigated away no longer waits for the answer
        if self.sender.send((self.id, result)).is_ok()
            && let Some(waker) = &self.waker
        {
            waker();
        }
    }
}

pub trait CommandRouter {
    // a call the capabilities allowed
    fn invoke(&self, call: CommandCall, reply: CommandReply);

    // an event the page emitted for the host
    fn event(&self, _window: &str, _name: &str, _payload: &str) {}
}

// which commands one set of windows may invoke from one set of origins; a pattern is `*`, an
// exact name, or a prefix ending in `*`, and only a pattern with a colon reaches a built-in
// `namespace:command`, so `*` grants the app's own commands and none of the desktop's
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    pub windows: Vec<String>,
    pub origins: Vec<String>,
    pub commands: Vec<String>,
}

// grants are additive and anything no grant names is denied
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    grants: Vec<Grant>,
}

impl Capabilities {
    pub fn new(grants: Vec<Grant>) -> Self {
        Self { grants }
    }

    pub fn grant(mut self, grant: Grant) -> Self {
        self.grants.push(grant);
        self
    }

    pub fn permits(&self, window: &str, origin: &str, command: &str) -> bool {
        self.grants.iter().any(|grant| {
            matches_any(&grant.windows, window)
                && matches_any(&grant.origins, origin)
                && matches_any(
                    grant
                        .commands
                        .iter()
                        .filter(|pattern| pattern.contains(':') || !command.contains(':')),
                    command,
                )
        })
    }
}

impl Capabilities {
    // whether any grant names this window at this origin, whatever commands it allows
    pub fn reaches(&self, window: &str, origin: &str) -> bool {
        self.grants
            .iter()
            .any(|grant| matches_any(&grant.windows, window) && matches_any(&grant.origins, origin))
    }
}

fn matches_any<'a>(patterns: impl IntoIterator<Item = &'a String>, value: &str) -> bool {
    patterns.into_iter().any(|pattern| {
        pattern == "*"
            || pattern == value
            || pattern
                .strip_suffix('*')
                .is_some_and(|prefix| value.starts_with(prefix))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(windows: &[&str], origins: &[&str], commands: &[&str]) -> Grant {
        let owned = |values: &[&str]| values.iter().map(|value| value.to_string()).collect();
        Grant {
            windows: owned(windows),
            origins: owned(origins),
            commands: owned(commands),
        }
    }

    #[test]
    fn capabilities_deny_by_default_and_match_patterns() {
        let origin = "https://app.ceri.invalid";
        let capabilities = Capabilities::new(vec![
            grant(&["main"], &[origin], &["greet", "window:*"]),
            grant(&["*"], &[origin], &["ping"]),
            grant(&["tools"], &[origin], &["*", "d*", "notification:*"]),
        ]);
        assert!(capabilities.permits("main", origin, "greet"));
        assert!(capabilities.permits("main", origin, "window:minimize"));
        assert!(capabilities.permits("settings", origin, "ping"));
        assert!(!capabilities.permits("settings", origin, "greet"));
        assert!(!capabilities.permits("main", "https://example.com", "greet"));
        assert!(!capabilities.permits("main", origin, "windows"));
        assert!(!Capabilities::default().permits("main", origin, "ping"));
        assert!(capabilities.permits("tools", origin, "greet"));
        assert!(capabilities.permits("tools", origin, "notification:show"));
        assert!(!capabilities.permits("tools", origin, "dialog:open"));
        assert!(!capabilities.permits("tools", origin, "window:close"));
    }
}
