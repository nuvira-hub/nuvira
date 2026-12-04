//! nuvira-agent: the controlled device from the command line (see `nuvira_agent::cli`).

fn main() -> anyhow::Result<()> {
    // Linux: before any thread (see the function).
    nuvira_agent::fixed_allocator_thresholds();
    // Started by the service, `NUVIRA_DATA_DIR` is its data folder (ProgramData on Windows).
    nuvira_crashlog::install("agent", env!("CARGO_PKG_VERSION"), nuvira_transport::identity::data_dir);
    // macOS: the black screens of privacy mode are this program started again.
    nuvira_input::privacy::overlay_if_asked();
    // macOS: the wallpaper's helper (see nuvira_capture::wallpaper).
    nuvira_capture::wallpaper::helper_if_asked();
    nuvira_annotate::helper_if_asked();
    nuvira_agent::cli::run(std::env::args_os())
}
