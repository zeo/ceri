#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use ceri::{App, Capabilities, Grant, WindowConfig};

#[derive(serde::Deserialize)]
struct Greeting {
    name: String,
}

fn main() -> Result<(), String> {
    App::new()
        .identifier("ceri-bench")
        .window(WindowConfig {
            title: "bench".into(),
            width: 900,
            height: 600,
            ..WindowConfig::default()
        })
        .assets(ceri::embedded_assets!())
        .command("greet", |greeting: Greeting| Ok(format!("hello {}", greeting.name)))
        .capabilities(Capabilities::new(vec![Grant {
            windows: vec!["main".into()],
            origins: vec![ceri::APP_ORIGIN.into()],
            commands: vec!["greet".into()],
        }]))
        .run()
}
