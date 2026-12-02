//! The installed software of this computer, as the agent would send it:
//! counts per source, user-facing entries, encoded size and parts, time.
//! Names are never printed.
//!
//! `cargo run --release -p nuvira-diagnostics --example software`
//! (`-- errors`: only the recent errors, read twice to see the time)

use prost::Message;
use std::collections::BTreeMap;
use std::time::Instant;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let only_errors = std::env::args().any(|a| a == "errors");
    for round in 1..=if only_errors { 0 } else { 2 } {
        let started = Instant::now();
        let (items, truncated) = nuvira_diagnostics::software();
        let listed = started.elapsed();
        let mut sources: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for i in &items {
            let s = sources.entry(i.source.clone()).or_default();
            s.0 += 1;
            s.1 += usize::from(i.user_facing);
        }
        let started = Instant::now();
        let hash = nuvira_diagnostics::software_hash(&items);
        let hashed = started.elapsed();
        let count = items.len();
        let facing = items.iter().filter(|i| i.user_facing).count();
        let with_version = items.iter().filter(|i| !i.version.is_empty()).count();
        let with_publisher = items.iter().filter(|i| !i.publisher.is_empty()).count();
        let with_date = items.iter().filter(|i| i.installed > 0).count();
        let with_size = items.iter().filter(|i| i.size > 0).count();
        let parts = nuvira_diagnostics::software_parts(items, truncated, 48 * 1024);
        let encoded: usize = parts.iter().map(|p| p.encoded_len()).sum();
        let largest = parts.iter().map(|p| p.encoded_len()).max().unwrap_or(0);
        println!("round {round}: listed in {} ms, hashed in {} µs", listed.as_millis(), hashed.as_micros());
        println!("  entries {count} (truncated {truncated}), user facing {facing}");
        for (source, (n, f)) in &sources {
            println!("  {source:10} {n:5} entries, {f:5} user facing");
        }
        println!(
            "  with version {with_version}, publisher {with_publisher}, install time {with_date}, size {with_size}"
        );
        println!(
            "  encoded {encoded} bytes in {} parts (largest {largest}), hash {}…",
            parts.len(),
            &hash[..12]
        );
    }
    for _ in 0..if only_errors { 2 } else { 1 } {
        recent_errors();
    }
}

fn recent_errors() {
    let started = Instant::now();
    let errors = nuvira_diagnostics::recent_errors();
    println!(
        "recent errors in {} ms: {}{} in 24 h, {} sources (counts {:?}), {} failed services, error {:?}",
        started.elapsed().as_millis(),
        errors.errors_24h,
        if errors.errors_capped { "+" } else { "" },
        errors.top_sources.len(),
        errors.top_sources.iter().map(|s| s.count).collect::<Vec<_>>(),
        errors.failed_services.len(),
        errors.error
    );
}
