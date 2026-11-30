//! Prints what the system tools see here (counts only), and with
//! `-- restart <unit>` restarts a service (Linux: a --user unit) to try it.
//!
//! cargo run --release -p nuvira-systools --example probe [-- restart NAME [SCOPE]]

use nuvira_proto::v1::{LogQuery, ServiceAction};
use std::time::Instant;

fn main() {
    let t = Instant::now();
    let mut p = nuvira_systools::Processes::new();
    let _ = p.list();
    println!("first list [{:?}]", t.elapsed());
    std::thread::sleep(std::time::Duration::from_millis(500));
    let t = Instant::now();
    let list = p.list();
    let endable = list.processes.iter().filter(|p| p.can_end).count();
    let busiest = list.processes.iter().max_by(|a, b| a.cpu.total_cmp(&b.cpu));
    println!(
        "processes: {} ({endable} may be ended), {} cpus, {} MB; busiest {:?} {:.1}% [{:?}]",
        list.processes.len(),
        list.cpus,
        list.memory_total >> 20,
        busiest.map(|p| &p.name),
        busiest.map_or(0.0, |p| p.cpu),
        t.elapsed()
    );
    let t = Instant::now();
    match nuvira_systools::services() {
        Ok(s) => {
            let count = |f: &dyn Fn(&nuvira_proto::v1::ServiceInfo) -> bool| {
                s.services.iter().filter(|x| f(x)).count()
            };
            println!(
                "services: {} (system {}, user {}, running {}, may change {}) [{:?}]",
                s.services.len(),
                count(&|x| x.scope == "system"),
                count(&|x| x.scope == "user"),
                count(&|x| x.state == "running"),
                count(&|x| x.can_change),
                t.elapsed()
            );
        }
        Err(e) => println!("services: {e}"),
    }
    let sources = match nuvira_systools::logs(&LogQuery::default()) {
        Ok(r) => r.sources,
        Err(e) => {
            println!("logs: {e}");
            Vec::new()
        }
    };
    for source in sources {
        for level in [0, 1] {
            let t = Instant::now();
            let q = LogQuery { source: source.clone(), level, since: 0, ..Default::default() };
            match nuvira_systools::logs(&q) {
                Ok(r) => println!(
                    "logs {source} level {level} last hour: {} entries, truncated {} [{:?}]",
                    r.entries.len(),
                    r.truncated,
                    t.elapsed()
                ),
                Err(e) => println!("logs {source} level {level}: {e}"),
            }
        }
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("restart")
        && let Some(name) = args.get(1)
    {
        let a = ServiceAction {
            name: name.clone(),
            scope: args.get(2).cloned().unwrap_or_else(|| "user".into()),
            action: "restart".into(),
            start: String::new(),
        };
        let t = Instant::now();
        println!("restart {name}: {:?} [{:?}]", nuvira_systools::service_action(&a), t.elapsed());
    }
}
