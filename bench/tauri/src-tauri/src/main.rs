#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[tauri::command]
fn greet(name: &str) -> String {
    format!("hello {name}")
}

#[tauri::command]
fn painted(visibility: &str) {
    if let Some(pipe) = std::env::var_os("BENCH_PAINTED") {
        let pipe = std::fs::OpenOptions::new().write(true).open(pipe);
        let _ = pipe.and_then(|mut pipe| std::io::Write::write_all(&mut pipe, visibility.as_bytes()));
    }
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![greet, painted])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
