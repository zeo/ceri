#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use ceri::{App, Capabilities, Grant, WindowConfig};

#[derive(serde::Deserialize)]
struct Greeting {
    name: String,
}

#[derive(serde::Deserialize)]
struct Painted {
    visibility: String,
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
        .command("painted", |painted: Painted| {
            if let Some(pipe) = std::env::var_os("BENCH_PAINTED") {
                let pipe = std::fs::OpenOptions::new().write(true).open(pipe);
                let _ = pipe.and_then(|mut pipe| {
                    std::io::Write::write_all(&mut pipe, painted.visibility.as_bytes())
                });
            }
            Ok(())
        })
        .capabilities(Capabilities::new(vec![Grant {
            windows: vec!["main".into()],
            origins: vec![ceri::APP_ORIGIN.into()],
            commands: vec!["greet".into(), "painted".into()],
        }]))
        .run()
}
