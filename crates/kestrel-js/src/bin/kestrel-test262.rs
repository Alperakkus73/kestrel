//! Parallel TC39 Test262 Conformance CLI Runner for `kestrel-js`.
//!
//! Usage:
//!   cargo run --release -p kestrel-js --bin kestrel-test262 -- /home/antigravity/test262-cache [subpath ...]

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use kestrel_js::test262::{run_test262_source, HarnessCache, Test262Outcome};

fn collect_js_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    items.sort();
    for path in items {
        if path.is_dir() {
            collect_js_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("js") {
            out.push(path);
        }
    }
}

fn category_key(test_root: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(test_root).unwrap_or(file);
    let mut parts = rel.iter().map(|p| p.to_string_lossy().into_owned());
    let first = parts.next().unwrap_or_default();
    let second = parts.next().unwrap_or_default();
    if second.is_empty() {
        first
    } else {
        format!("{first}/{second}")
    }
}

fn normalize_failure_bucket(msg: &str) -> String {
    let trimmed = msg.trim();
    if trimmed.len() <= 90 {
        trimmed.to_owned()
    } else {
        let mut s = trimmed.chars().take(90).collect::<String>();
        s.push_str("...");
        s
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("Usage: kestrel-test262 <path-to-tc39-test262> [subdir ...]");
        std::process::exit(2);
    }

    let root = PathBuf::from(&args[0]);
    let harness_dir = root.join("harness");
    let test_root = root.join("test");

    let harness = HarnessCache::load_from_dir(&harness_dir).unwrap_or_else(|e| {
        eprintln!(
            "Failed to load harness directory '{}': {e}",
            harness_dir.display()
        );
        std::process::exit(1);
    });

    let mut files = Vec::new();
    if args.len() == 1 {
        collect_js_files(&test_root, &mut files);
    } else {
        for sub in &args[1..] {
            let p = test_root.join(sub);
            if p.is_file() {
                files.push(p);
            } else {
                collect_js_files(&p, &mut files);
            }
        }
    }

    let start = Instant::now();
    let total_files = files.len();
    let next_idx = AtomicUsize::new(0);
    let done_count = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(2, 6))
        .unwrap_or(2);

    // Per-category stats: (passed, failed, skipped)
    let stats: Mutex<BTreeMap<String, (usize, usize, usize)>> = Mutex::new(BTreeMap::new());
    let fail_buckets: Mutex<HashMap<String, usize>> = Mutex::new(HashMap::new());
    let panic_files: Mutex<Vec<String>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut local_stats: BTreeMap<String, (usize, usize, usize)> = BTreeMap::new();
                let mut local_buckets: HashMap<String, usize> = HashMap::new();
                let mut local_panics: Vec<String> = Vec::new();

                loop {
                    let i = next_idx.fetch_add(1, Ordering::Relaxed);
                    if i >= total_files {
                        break;
                    }
                    let path = &files[i];
                    let cat = category_key(&test_root, path);
                    let entry = local_stats.entry(cat).or_insert((0, 0, 0));

                    let Ok(source) = std::fs::read_to_string(path) else {
                        entry.2 += 1;
                        continue;
                    };
                    let spec = path.to_string_lossy();
                    let t0 = Instant::now();
                    let outcome =
                        run_test262_source(&source, &spec, &harness, path.parent());
                    let dt = t0.elapsed();
                    if dt.as_millis() > 500 {
                        eprintln!("[slow {}ms] {spec}", dt.as_millis());
                    }
                    let done = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                    if done % 5000 == 0 {
                        eprintln!(
                            "[progress] {done}/{total_files} ({:.1}s)",
                            start.elapsed().as_secs_f64()
                        );
                    }
                    match outcome {
                        Test262Outcome::Pass => entry.0 += 1,
                        Test262Outcome::Fail(reason) => {
                            entry.1 += 1;
                            if reason.contains("PANIC") {
                                local_panics.push(spec.into_owned());
                            }
                            *local_buckets
                                .entry(normalize_failure_bucket(&reason))
                                .or_insert(0) += 1;
                        }
                        Test262Outcome::Skip(_) => entry.2 += 1,
                    }
                }

                let mut gs = stats.lock().unwrap();
                for (k, (p, f, s)) in local_stats {
                    let e = gs.entry(k).or_insert((0, 0, 0));
                    e.0 += p;
                    e.1 += f;
                    e.2 += s;
                }
                let mut gb = fail_buckets.lock().unwrap();
                for (k, c) in local_buckets {
                    *gb.entry(k).or_insert(0) += c;
                }
                if !local_panics.is_empty() {
                    panic_files.lock().unwrap().extend(local_panics);
                }
            });
        }
    });

    let elapsed = start.elapsed().as_secs_f64();
    let stats = stats.into_inner().unwrap();
    let fail_buckets = fail_buckets.into_inner().unwrap();
    let panic_files = panic_files.into_inner().unwrap();

    let mut total_pass = 0usize;
    let mut total_fail = 0usize;
    let mut total_skip = 0usize;

    println!(
        "\n=== Official TC39 Test262 Conformance Report ({threads} threads, {elapsed:.2}s) ==="
    );
    println!(
        "{:<34} {:>8} {:>8} {:>8} {:>9}",
        "Category", "Passed", "Failed", "Skipped", "Pass %"
    );
    println!("{}", "-".repeat(71));

    for (cat, (p, f, s)) in &stats {
        total_pass += p;
        total_fail += f;
        total_skip += s;
        let run = p + f;
        let pct = if run > 0 {
            (*p as f64 / run as f64) * 100.0
        } else {
            0.0
        };
        println!("{cat:<34} {p:>8} {f:>8} {s:>8} {pct:>8.2}%");
    }

    let total_run = total_pass + total_fail;
    let total_pct = if total_run > 0 {
        (total_pass as f64 / total_run as f64) * 100.0
    } else {
        0.0
    };
    println!("{}", "-".repeat(71));
    println!(
        "{:<34} {:>8} {:>8} {:>8} {:>8.2}%",
        "TOTAL", total_pass, total_fail, total_skip, total_pct
    );
    println!(
        "Panics: {} | Rate: {:.0} tests/sec\n",
        panic_files.len(),
        total_run as f64 / elapsed.max(0.001)
    );

    if !panic_files.is_empty() {
        println!("Panic sample (first 10):");
        for p in panic_files.iter().take(10) {
            println!("  PANIC: {p}");
        }
        println!();
    }

    let mut top_buckets: Vec<(String, usize)> = fail_buckets.into_iter().collect();
    top_buckets.sort_by_key(|a| std::cmp::Reverse(a.1));
    println!("Top 25 Failure Buckets:");
    for (msg, count) in top_buckets.into_iter().take(25) {
        println!("  {count:>6}x  {msg}");
    }
}
