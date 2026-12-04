//! nuvira-viewer: the remote session window (see the `nuvira_viewer` library).

fn main() -> anyhow::Result<()> {
    nuvira_crashlog::install("viewer", env!("CARGO_PKG_VERSION"), nuvira_transport::identity::data_dir);
    nuvira_viewer::run(std::env::args_os())
}
