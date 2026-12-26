//! Memory breakdown report (`ward --memory-report` and SIGUSR1 handler inside the running GUI).

#[cfg(feature = "gui")]
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "gui")]
use gtk4 as gtk;
#[cfg(feature = "gui")]
use gtk::prelude::*;
use ward_core::WardPaths;

#[cfg(feature = "gui")]
use crate::widgets;

pub fn report_file(paths: &WardPaths) -> PathBuf {
    let _ = fs::create_dir_all(&paths.state_dir);
    paths.state_dir.join("ward-memory.txt")
}

#[cfg(feature = "gui")]
fn parse_rollup(pid: &str) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    let Ok(txt) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) else {
        return map;
    };
    for line in txt.lines() {
        if let Some((k, rest)) = line.split_once(':')
            && let Some(num) = rest.split_whitespace().next()
            && let Ok(kb) = num.parse::<u64>()
        {
            map.insert(k.trim().to_string(), kb);
        }
    }
    map
}

#[cfg(feature = "gui")]
fn top_mappings(pid: &str, top: usize) -> Vec<String> {
    let Ok(txt) = fs::read_to_string(format!("/proc/{pid}/smaps")) else {
        return Vec::new();
    };
    let mut rss: HashMap<String, u64> = HashMap::new();
    let mut priv_mem: HashMap<String, u64> = HashMap::new();
    let mut name = "[anon]".to_string();

    for line in txt.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if let Some(first) = parts.first()
            && first.contains('-')
            && !first.ends_with(':')
        {
            name = if parts.len() > 5 {
                parts[5..].join(" ")
            } else {
                "[anon]".to_string()
            };
        } else if line.starts_with("Rss:")
            && let Some(v) = parts.get(1).and_then(|s| s.parse::<u64>().ok())
        {
            *rss.entry(name.clone()).or_default() += v;
        } else if (line.starts_with("Private_Clean:") || line.starts_with("Private_Dirty:"))
            && let Some(v) = parts.get(1).and_then(|s| s.parse::<u64>().ok())
        {
            *priv_mem.entry(name.clone()).or_default() += v;
        }
    }

    let mut items: Vec<(String, u64, u64)> = priv_mem
        .into_iter()
        .filter(|(_, p)| *p >= 1024)
        .map(|(n, p)| {
            let r = rss.get(&n).copied().unwrap_or(0);
            (n, p, r)
        })
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1));
    items
        .into_iter()
        .take(top)
        .map(|(n, p, r)| format!("{p:9} kB private {r:9} kB resident  {n}"))
        .collect()
}

#[cfg(feature = "gui")]
pub fn build_report() -> String {
    let pid = std::process::id();
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let mut lines = vec![
        format!("Ward (Rust) memory report, {now}, pid {pid}"),
        format!(
            "GTK {}.{}.{}",
            gtk::major_version(),
            gtk::minor_version(),
            gtk::micro_version()
        ),
    ];

    let env_keys = [
        "GSK_RENDERER",
        "GDK_DISABLE",
        "GDK_DEBUG",
        "WARD_RENDERER",
        "XDG_SESSION_TYPE",
    ];
    let env_line: Vec<String> = env_keys
        .iter()
        .map(|k| format!("{k}={}", std::env::var(k).unwrap_or_default()))
        .collect();
    lines.push(format!("environment: {}", env_line.join("  ")));

    let r = parse_rollup("self");
    let rss_mb = r.get("Rss").copied().unwrap_or(0) / 1024;
    let anon_mb = r.get("Anonymous").copied().unwrap_or(0) / 1024;
    let priv_mb = (r.get("Private_Clean").copied().unwrap_or(0)
        + r.get("Private_Dirty").copied().unwrap_or(0))
        / 1024;
    let swap_mb = r.get("Swap").copied().unwrap_or(0) / 1024;
    lines.push(format!(
        "resident {rss_mb} MB, anonymous {anon_mb} MB, private {priv_mb} MB, swapped {swap_mb} MB"
    ));

    if let Ok(entries) = fs::read_dir("/proc/self/task") {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for ent in entries.flatten() {
            if let Ok(comm) = fs::read_to_string(ent.path().join("comm")) {
                *counts.entry(comm.trim().to_string()).or_default() += 1;
            }
        }
        let total: usize = counts.values().sum();
        let mut sorted: Vec<_> = counts.into_iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1));
        let desc: Vec<String> = sorted
            .into_iter()
            .map(|(n, c)| if c > 1 { format!("{n} x{c}") } else { n })
            .collect();
        lines.push(format!("threads {total}: {}", desc.join(", ")));
    }

    let (cnt, max_cnt, mb, max_mb, neg) = widgets::texture_cache_stats();
    lines.push(format!(
        "decoded images cached: {cnt}/{max_cnt}, {mb}/{max_mb} MB (negative {neg})"
    ));

    let toplevels: Vec<String> = gtk::Window::list_toplevels()
        .into_iter()
        .map(|w| w.type_().name().to_string())
        .collect();
    lines.push(format!("windows: {}", toplevels.join(", ")));

    lines.push(String::new());
    lines.push("biggest mappings:".to_string());
    lines.extend(top_mappings("self", 30));
    lines.join("\n") + "\n"
}

#[cfg(feature = "gui")]
pub fn write_report(paths: &WardPaths) {
    let dest = report_file(paths);
    let tmp = dest.with_extension("txt.tmp");
    let text = build_report();
    if fs::write(&tmp, text).is_ok() {
        let _ = fs::rename(&tmp, &dest);
    }
}

/// CLI handler for `ward --memory-report`: signal running `ward` process with SIGUSR1 and print report.
pub fn run_cli(paths: &WardPaths) -> anyhow::Result<i32> {
    let my_pid = std::process::id();
    let my_uid = libc_uid();
    let mut pids = Vec::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for ent in entries.flatten() {
            let name = ent.file_name();
            let s = name.to_string_lossy();
            let Ok(pid) = s.parse::<u32>() else {
                continue;
            };
            if pid == my_pid {
                continue;
            }
            if let Ok(comm) = fs::read_to_string(ent.path().join("comm"))
                && comm.trim() == "ward"
                && process_uid(&ent.path()) == Some(my_uid)
            {
                pids.push(pid);
            }
        }
    }
    if pids.is_empty() {
        println!("Ward is not running.");
        return Ok(1);
    }

    let path = report_file(paths);
    for pid in pids {
        let before = fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        let _ = std::process::Command::new("kill")
            .args(["-USR1", &pid.to_string()])
            .status();
        let mut answered = false;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            if let Ok(meta) = fs::metadata(&path)
                && let Ok(mod_t) = meta.modified()
                && mod_t > before
            {
                answered = true;
                break;
            }
        }
        if !answered {
            println!("Ward (pid {pid}) did not answer.");
            continue;
        }
        std::thread::sleep(Duration::from_millis(100));
        if let Ok(txt) = fs::read_to_string(&path) {
            println!("{txt}");
        }
    }
    println!("\n(also saved in {})", path.display());
    let _ = SystemTime::now();
    Ok(0)
}

fn process_uid(proc_dir: &std::path::Path) -> Option<u32> {
    let status = fs::read_to_string(proc_dir.join("status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

fn libc_uid() -> u32 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Uid:")?.split_whitespace().next()?.parse().ok())
        })
        .unwrap_or(0)
}
