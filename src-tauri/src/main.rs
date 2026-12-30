#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Err(message) = e_lib::run() {
        eprintln!("e could not start: {message}");
        #[cfg(windows)]
        {
            #[link(name = "user32")]
            extern "system" {
                fn MessageBoxW(parent: isize, text: *const u16, title: *const u16, flags: u32) -> i32;
            }
            let text: Vec<_> = message.encode_utf16().chain(Some(0)).collect();
            let title: Vec<_> = "e - Cannot start".encode_utf16().chain(Some(0)).collect();
            // Sessions must open before the WebView or any worktree cleanup starts.
            unsafe { MessageBoxW(0, text.as_ptr(), title.as_ptr(), 0x10); }
        }
        std::process::exit(1);
    }
}
