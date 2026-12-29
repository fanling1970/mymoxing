#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
fn main() {
    mymoxing::builder()
        .build(tauri::generate_context!())
        .expect("无法初始化 mymoxing")
        .run(|_, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                mymoxing::shutdown();
            }
        })
}
