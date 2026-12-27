//! Command line host. Tables are folders with a `_delta_log`, or `.parquet` files.
//!
//!     sipql data/lake "select count(*) from trips"
//!     sipql data/lake --batch < queries.jsonl

use serde_json::{json, Value as Json};
use sipql::wasm::Session;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

fn now() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

type Res<T> = Result<T, String>;

struct Host {
    session: Session,
    open: HashMap<String, File>,
    fetched: u64,
    requests: u64,
}

impl Host {
    /// Answer the engine's requests from disk, repeating until the command finishes.
    fn call(&mut self, msg: &Json) -> Res<Json> {
        loop {
            let r = self.session.call(&msg.to_string());
            if let Some(e) = r["error"].as_str() {
                return Err(e.into());
            }
            for q in r["requests"].as_array().into_iter().flatten() {
                let path = q["path"].as_str().unwrap_or("");
                let (offset, len) = (q["offset"].as_u64().unwrap_or(0), q["len"].as_u64().unwrap_or(0));
                if !self.open.contains_key(path) {
                    self.open.insert(path.into(), File::open(path).map_err(|e| format!("{path}: {e}"))?);
                }
                let f = self.open.get_mut(path).unwrap();
                let mut buf = vec![0; len as usize];
                f.seek(SeekFrom::Start(offset))
                    .and_then(|_| f.read_exact(&mut buf))
                    .map_err(|e| format!("{path}: {e}"))?;
                self.fetched += len;
                self.requests += 1;
                self.session.engine.store.supply(q["file"].as_u64().unwrap_or(0) as usize, offset, buf);
            }
            if r["status"] == "done" || r["status"] == "started" {
                return Ok(r);
            }
        }
    }

    fn run(&mut self, sql: &str, options: &Json, cap: u64) -> Res<Json> {
        (self.fetched, self.requests) = (0, 0);
        let t = Instant::now();
        let start = self.call(&json!({ "cmd": "start", "sql": sql, "options": options, "cap": cap }))?;
        if start["explain"] == true {
            return Ok(json!({ "explain": start["text"] }));
        }
        let mut out = self.call(&json!({ "cmd": "step", "budget_ms": 1e9 }))?;
        out["columns"] = start["columns"].clone();
        out["plan"] = start["text"].clone();
        out["ms"] = (t.elapsed().as_secs_f64() * 1000.0).into();
        out["fetched"] = self.fetched.into();
        out["request_count"] = self.requests.into();
        Ok(out)
    }

    fn open_lake(&mut self, root: &Path) -> Res<()> {
        let mut found = vec![];
        if root.is_file() || root.join("_delta_log").is_dir() {
            found.push(root.to_path_buf());
        } else {
            let dir = std::fs::read_dir(root).map_err(|e| format!("{}: {e}", root.display()))?;
            found.extend(dir.flatten().map(|e| e.path()));
            found.sort();
        }
        for p in found {
            let name = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let path = p.to_string_lossy().replace('\\', "/");
            let log = p.join("_delta_log");
            if log.is_dir() {
                let mut commits = vec![];
                while let Ok(t) = std::fs::read_to_string(log.join(format!("{:020}.json", commits.len()))) {
                    commits.push(t);
                }
                self.call(&json!({ "cmd": "add_delta", "name": name, "base": path, "commits": commits }))?;
            } else if p.extension().is_some_and(|e| e == "parquet") {
                let size = p.metadata().map_err(|e| e.to_string())?.len();
                self.call(&json!({ "cmd": "add_parquet", "name": name, "path": path, "size": size }))?;
            }
        }
        if self.session.engine.tables().is_empty() {
            return Err(format!("No tables found in {}", root.display()));
        }
        Ok(())
    }
}

fn show(r: &Json) {
    if let Some(t) = r["explain"].as_str() {
        print!("{t}");
        return;
    }
    let cell = |v: &Json| match v {
        Json::String(s) => s.clone(),
        Json::Null => "NULL".into(),
        v => v.to_string(),
    };
    let head: Vec<String> = r["columns"].as_array().unwrap().iter().map(|c| cell(&c["name"])).collect();
    let rows: Vec<Vec<String>> =
        r["rows"].as_array().unwrap().iter().map(|r| r.as_array().unwrap().iter().map(cell).collect()).collect();
    let width: Vec<usize> = (0..head.len())
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0).max(head[i].chars().count()))
        .collect();
    let line = |r: &[String]| r.iter().zip(&width).map(|(c, w)| format!("{c:<w$}")).collect::<Vec<_>>().join("  ");
    println!("{}", line(&head).trim_end());
    println!("{}", width.iter().map(|w| "-".repeat(*w)).collect::<Vec<_>>().join("  "));
    rows.iter().for_each(|r| println!("{}", line(r).trim_end()));
    println!(
        "\n{} rows in {:.0} ms, {:.2} MB read in {} requests",
        r["total_rows"],
        r["ms"].as_f64().unwrap_or(0.0),
        r["bytes_read"].as_f64().unwrap_or(0.0) / 1e6,
        r["request_count"]
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() != 2 {
        eprintln!("Usage: sipql <folder or file> \"<query>\"\n       sipql <folder or file> --batch   (one JSON query per line on stdin)");
        std::process::exit(2);
    }
    let mut host = Host { session: Session::new(now), open: HashMap::new(), fetched: 0, requests: 0 };
    let fail = |e: String| -> ! {
        eprintln!("Error: {e}");
        std::process::exit(1)
    };
    if let Err(e) = host.open_lake(Path::new(&args[0])) {
        fail(e);
    }
    if args[1] != "--batch" {
        match host.run(&args[1], &json!({}), 100) {
            Ok(r) => show(&r),
            Err(e) => fail(e),
        }
        return;
    }
    // For tests: {"sql": ..., "options": {...}} per line in, one JSON result per line out.
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let q: Json = serde_json::from_str(&line).unwrap_or(json!({ "sql": line }));
        if q["cold"] == true {
            host.session.engine.store.clear_cache();
        }
        let mut r = host
            .run(q["sql"].as_str().unwrap_or(""), &q["options"], q["cap"].as_u64().unwrap_or(1_000_000))
            .unwrap_or_else(|e| json!({ "error": e }));
        if q["trace"] != true {
            r.as_object_mut().unwrap().remove("trace");
        }
        if writeln!(out, "{r}").and_then(|_| out.flush()).is_err() {
            return;
        }
    }
}
