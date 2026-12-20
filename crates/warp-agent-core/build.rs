//! Build facts for the headless core: the app's About path and the future CLI
//! report the same commit, channel and release. The Windows resource block is
//! the application crate's; the shared facts are emitted here too.

fn main() {
    warpui_kit_build::emit(warpui_kit_build::AppInfo::new(
        "Warp Agent",
        "Chat client over opencode serve and dsh web",
        "warp-agent.exe",
    ));
}
