//! The boundary with JavaScript: JSON messages through linear memory, no generated glue.
//!
//! The host writes a JSON command into memory from `sip_alloc`, calls `sip_call`, and reads
//! back a JSON reply. File bytes arrive through `sip_supply` without passing through JSON.
//! The CLI uses the same [`Session`], so both hosts run identical code.

use crate::engine::{Engine, Query, Step};
use crate::optimize::Options;
use crate::plan::Plan;
use crate::types::*;
use serde_json::{json, Map, Value as Json};

pub struct Session {
    pub engine: Engine,
    query: Option<Running>,
}

struct Running {
    q: Query,
    rows: Vec<Json>,
    total: u64,
    cap: usize,
}

/// Integers that a JavaScript number cannot hold exactly are sent as text.
const SAFE_INT: i64 = 1 << 53;

pub fn to_json(v: Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => b.into(),
        Value::Int(i) if i.abs() > SAFE_INT => i.to_string().into(),
        Value::Int(i) => i.into(),
        Value::Float(f) => serde_json::Number::from_f64(f).map_or_else(|| f.to_string().into(), Json::Number),
        Value::Str(s) => s.to_string().into(),
        Value::Date(d) => format_date(d).into(),
        Value::Timestamp(t) => format_timestamp(t).into(),
    }
}

impl Session {
    pub fn new(now: fn() -> f64) -> Session {
        Session { engine: Engine::new(now), query: None }
    }

    pub fn call(&mut self, msg: &str) -> Json {
        let r = serde_json::from_str(msg).map_err(|e| e.to_string()).and_then(|m: Json| self.dispatch(&m));
        r.unwrap_or_else(|e| {
            self.query = None;
            json!({ "status": "error", "error": e })
        })
    }

    fn dispatch(&mut self, m: &Json) -> Result<Json> {
        let text = |k: &str| m[k].as_str().ok_or(format!("{k} is missing"));
        match text("cmd")? {
            "add_delta" => {
                let commits: Vec<String> = m["commits"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c.as_str().map(String::from))
                    .collect();
                let history = self.engine.add_delta(text("name")?, text("base")?, &commits)?;
                let history: Vec<Json> = history
                    .iter()
                    .map(|c| {
                        json!({
                            "version": c.version, "operation": c.operation, "added": c.added, "removed": c.removed,
                            "timestamp": c.timestamp.map(format_timestamp),
                        })
                    })
                    .collect();
                let table = self.describe(text("name")?)?;
                Ok(json!({ "status": "done", "history": history, "table": table }))
            }
            "add_parquet" => {
                let size = m["size"].as_u64().ok_or("size is missing")?;
                match self.engine.add_parquet(text("name")?, text("path")?, size)? {
                    None => Ok(json!({ "status": "pending", "requests": self.requests() })),
                    Some(meta) => {
                        let table = self.describe(text("name")?)?;
                        Ok(json!({ "status": "done", "table": table, "skipped": meta.skipped }))
                    }
                }
            }
            "start" => {
                let mut options = Options::all(true);
                for (k, v) in m["options"].as_object().into_iter().flatten() {
                    if !options.set(k, v.as_bool().unwrap_or(true)) {
                        return Err(format!("There is no option {k}"));
                    }
                }
                let q = self.engine.prepare(text("sql")?, options)?;
                let plan = q.plan.clone();
                let reply = json!({
                    "status": "started",
                    "explain": q.explain,
                    "columns": q.schema.iter().map(|f| json!({ "name": f.name, "type": f.ty.name() })).collect::<Vec<_>>(),
                    "plan": plan_json(&plan, &mut 0),
                    "text": plan.explain(),
                });
                self.query =
                    Some(Running { q, rows: vec![], total: 0, cap: m["cap"].as_u64().unwrap_or(1000) as usize });
                Ok(reply)
            }
            "step" => self.step(m["budget_ms"].as_f64().unwrap_or(40.0)),
            "cancel" => {
                self.query = None;
                Ok(json!({ "status": "done" }))
            }
            "clear_cache" => {
                self.engine.store.clear_cache();
                Ok(json!({ "status": "done" }))
            }
            c => Err(format!("Unknown command {c}")),
        }
    }

    fn describe(&mut self, name: &str) -> Result<Json> {
        let t = self.engine.table(name, None)?;
        Ok(json!({
            "name": t.name,
            "version": t.version,
            "rows": t.files.iter().map(|f| f.rows.unwrap_or(0)).sum::<u64>(),
            "bytes": t.files.iter().map(|f| f.size).sum::<u64>(),
            "files": t.files.iter().map(|f| json!({
                "path": f.path, "size": f.size, "rows": f.rows, "label": f.label(),
            })).collect::<Vec<_>>(),
            "columns": t.fields.iter().map(|(n, t)| json!({ "name": n, "type": t.name() })).collect::<Vec<_>>(),
        }))
    }

    fn requests(&mut self) -> Vec<Json> {
        let store = &mut self.engine.store;
        let reqs = store.take_requests();
        reqs.iter()
            .map(|r| json!({ "file": r.file, "path": store.files[r.file].path, "offset": r.offset, "len": r.len }))
            .collect()
    }

    fn step(&mut self, budget_ms: f64) -> Result<Json> {
        let run = self.query.as_mut().ok_or("No query is running")?;
        // Batches are collected until the budget is spent, so the host is not called for each.
        let step = self.engine.step(&mut run.q, budget_ms)?;
        let status = match step {
            Step::Done => "done",
            Step::Pending => "pending",
            Step::Batch(b) => {
                for i in 0..b.len.min(run.cap.saturating_sub(run.rows.len())) {
                    run.rows.push(b.cols.iter().map(|c| to_json(c.get(i))).collect());
                }
                run.total += b.len as u64;
                "running"
            }
        };
        let total = run.total;
        let mut out = Map::new();
        out.insert("status".into(), status.into());
        out.insert("requests".into(), self.requests().into());
        out.insert("bytes_read".into(), self.engine.store.bytes_read().into());
        out.insert("total_rows".into(), total.into());
        if status == "done" {
            let run = self.query.take().unwrap();
            out.insert("rows".into(), run.rows.into());
            out.insert("nodes".into(), run.q.stats.iter().map(|s| json!([s.rows, s.ms])).collect());
            out.insert("trace".into(), trace_json(&run.q));
        }
        Ok(Json::Object(out))
    }

    /// The read map so far, for drawing progress while a query runs.
    pub fn trace(&self) -> Json {
        self.query.as_ref().map_or(Json::Null, |r| trace_json(&r.q))
    }
}

fn plan_json(p: &Plan, id: &mut usize) -> Json {
    let me = *id;
    *id += 1;
    let (op, detail) = p.describe();
    let kids: Vec<Json> = p.inputs().into_iter().map(|c| plan_json(c, id)).collect();
    json!({ "id": me, "op": op, "detail": detail, "children": kids })
}

fn trace_json(q: &Query) -> Json {
    q.trace
        .iter()
        .map(|f| {
            json!({
                "table": f.table,
                "path": f.path,
                "label": f.label,
                "size": f.size,
                "rows": f.rows,
                "state": f.state,
                "names": f.groups.first().map(|g| g.names.as_ref().clone()).unwrap_or_default(),
                "groups": f.groups.iter().map(|g| json!({
                    "rows": g.rows,
                    "state": g.state,
                    "sizes": g.sizes,
                    "reads": g.reads.iter().map(|(c, b, r)| {
                        let mut merged: Vec<(u64, u64)> = vec![];
                        for x in r {
                            match merged.last_mut() {
                                Some(l) if l.1 == x.0 => l.1 = x.1,
                                _ => merged.push(*x),
                            }
                        }
                        json!([c, b, merged])
                    }).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

#[cfg(target_arch = "wasm32")]
mod ffi {
    use super::Session;
    use std::cell::RefCell;

    #[link(wasm_import_module = "env")]
    extern "C" {
        fn now_ms() -> f64;
        fn on_panic(ptr: *const u8, len: usize);
    }

    fn now() -> f64 {
        unsafe { now_ms() }
    }

    thread_local! {
        static SESSION: RefCell<Session> = RefCell::new(Session::new(now));
        static REPLY: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    #[no_mangle]
    pub extern "C" fn sip_init() {
        std::panic::set_hook(Box::new(|info| {
            let s = info.to_string();
            unsafe { on_panic(s.as_ptr(), s.len()) }
        }));
    }

    /// Memory for the host to write into. `sip_call` and `sip_supply` take ownership of it.
    #[no_mangle]
    pub extern "C" fn sip_alloc(len: usize) -> *mut u8 {
        let mut v = Vec::<u8>::with_capacity(len);
        let p = v.as_mut_ptr();
        std::mem::forget(v);
        p
    }

    fn reply(s: String) -> u64 {
        REPLY.with(|r| {
            let mut r = r.borrow_mut();
            *r = s.into_bytes();
            (r.as_ptr() as u64) << 32 | r.len() as u64
        })
    }

    /// # Safety
    /// `ptr` must come from `sip_alloc(len)` and be fully written.
    #[no_mangle]
    pub unsafe extern "C" fn sip_call(ptr: *mut u8, len: usize) -> u64 {
        let msg = String::from_utf8_lossy(&Vec::from_raw_parts(ptr, len, len)).into_owned();
        reply(SESSION.with(|s| s.borrow_mut().call(&msg)).to_string())
    }

    /// # Safety
    /// `ptr` must come from `sip_alloc(len)` and be fully written.
    #[no_mangle]
    pub unsafe extern "C" fn sip_supply(file: usize, offset: f64, ptr: *mut u8, len: usize) {
        let bytes = Vec::from_raw_parts(ptr, len, len);
        SESSION.with(|s| s.borrow_mut().engine.store.supply(file, offset as u64, bytes));
    }

    #[no_mangle]
    pub extern "C" fn sip_trace() -> u64 {
        reply(SESSION.with(|s| s.borrow().trace()).to_string())
    }
}
