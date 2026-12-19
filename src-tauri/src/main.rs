#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod engine;

#[tauri::command]
async fn api(path: String, body: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
    // il lavoro (anche di rete) gira su un thread dedicato: la finestra non si blocca
    tauri::async_runtime::spawn_blocking(move || {
        engine::api(&path, body.unwrap_or(serde_json::Value::Null))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![api])
        .run(tauri::generate_context!())
        .expect("errore avvio app");
}
