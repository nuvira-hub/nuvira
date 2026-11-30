//! Prints this computer's disk health and pending updates as the agent would
//! read them (counts, states and timings; no update titles).
//! `cargo run --release -p nuvira-diagnostics --example diag`

use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("nuvira_diagnostics=debug")),
        )
        .with_writer(std::io::stderr)
        .init();
    let started = Instant::now();
    let disks = nuvira_diagnostics::disks();
    println!("disks: {} in {} ms", disks.len(), started.elapsed().as_millis());
    for d in &disks {
        println!(
            "  {} | {} | bus {:?} media {:?} | state {} | {} GB | {} C | wear {}% | {} h | errors {}",
            d.name,
            d.model,
            d.bus,
            d.media,
            d.state,
            d.size / 1_000_000_000,
            d.temperature_c,
            d.wear_percent,
            d.power_on_hours,
            d.media_errors
        );
    }

    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let started = Instant::now();
    let u = nuvira_diagnostics::updates(None, now);
    println!("updates: in {} ms", started.elapsed().as_millis());
    println!(
        "  source {:?} pending {} security {} important {} reboot {:?} titles {}",
        u.source,
        u.pending,
        u.security,
        u.important,
        u.reboot_required,
        u.titles.len()
    );
    let age = |t: i64| if t == 0 { "unknown".to_string() } else { format!("{} h ago", (now - t) / 3600) };
    println!("  last check {} | last install {}", age(u.last_check), age(u.last_install));
    println!("  security since {} | reboot since {}", u.security_since, u.reboot_since);
    if !u.error.is_empty() {
        println!("  error: {}", u.error);
    }
    // A second call carries the "since" values.
    let again = nuvira_diagnostics::updates(Some(&u), now + 60);
    println!("  second call: security since {} | reboot since {}", again.security_since, again.reboot_since);
}
