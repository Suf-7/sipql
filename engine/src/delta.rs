//! Delta Lake tables: replay the transaction log to find the live files and their statistics.
//!
//! The log is the cheapest index a lakehouse has. Its per-file minimum and maximum values let
//! the planner drop whole files without opening them.

use crate::parquet::meta::Stats;
use crate::types::{parse_date, parse_timestamp, DataType, Result, Value};
use serde_json::Value as Json;
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub struct DeltaFile {
    pub path: String,
    pub size: u64,
    pub rows: Option<u64>,
    pub stats: HashMap<String, Stats>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub version: u64,
    pub fields: Vec<(String, DataType)>,
    pub files: Vec<DeltaFile>,
}

#[derive(Clone, Debug)]
pub struct Commit {
    pub version: u64,
    pub timestamp: Option<i64>,
    pub operation: String,
    pub added: usize,
    pub removed: usize,
}

pub struct DeltaLog {
    commits: Vec<Vec<Json>>,
}

fn field_type(t: &Json) -> Option<DataType> {
    Some(match t.as_str()? {
        "integer" | "long" | "short" | "byte" => DataType::Int,
        "double" | "float" => DataType::Float,
        "string" | "binary" => DataType::Str,
        "boolean" => DataType::Bool,
        "date" => DataType::Date,
        "timestamp" | "timestamp_ntz" => DataType::Timestamp,
        d if d.starts_with("decimal") => DataType::Float,
        _ => return None,
    })
}

/// `max` bounds need care: some writers cut timestamps to milliseconds, rounding them down.
fn stat(v: Option<&Json>, ty: DataType, is_max: bool) -> Option<Value> {
    let v = v?;
    match ty {
        DataType::Int => v.as_i64().map(Value::Int),
        DataType::Float => v.as_f64().map(Value::Float),
        DataType::Str => v.as_str().map(|s| Value::Str(s.into())),
        DataType::Bool => v.as_bool().map(Value::Bool),
        DataType::Date => v.as_str().and_then(parse_date).map(Value::Date),
        DataType::Timestamp => {
            v.as_str().and_then(parse_timestamp).map(|t| Value::Timestamp(if is_max { t + 999 } else { t }))
        }
        DataType::Null => None,
    }
}

/// Paths in the log are URL encoded.
fn decode_path(p: &str) -> String {
    let b = p.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < b.len() {
        let hex = p.get(i + 1..i + 3).filter(|_| b[i] == b'%').and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(h) => {
                out.push(h);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl DeltaLog {
    /// `texts[i]` is the content of commit `i`, starting at version 0.
    pub fn parse(texts: &[String]) -> Result<DeltaLog> {
        let mut commits = vec![];
        for (v, t) in texts.iter().enumerate() {
            let mut actions = vec![];
            for line in t.lines().filter(|l| !l.trim().is_empty()) {
                actions.push(serde_json::from_str(line).map_err(|e| format!("Delta commit {v} is not valid: {e}"))?);
            }
            commits.push(actions);
        }
        if commits.is_empty() {
            return Err("The Delta log is empty".into());
        }
        Ok(DeltaLog { commits })
    }

    pub fn latest(&self) -> u64 {
        self.commits.len() as u64 - 1
    }

    pub fn history(&self) -> Vec<Commit> {
        self.commits
            .iter()
            .enumerate()
            .map(|(v, actions)| {
                let info = actions.iter().find_map(|a| a.get("commitInfo"));
                let count = |k| actions.iter().filter(|a| a.get(k).is_some()).count();
                Commit {
                    version: v as u64,
                    timestamp: info.and_then(|i| i["timestamp"].as_i64()).map(|ms| ms * 1000),
                    operation: info.and_then(|i| i["operation"].as_str()).unwrap_or("UNKNOWN").into(),
                    added: count("add"),
                    removed: count("remove"),
                }
            })
            .collect()
    }

    pub fn snapshot(&self, version: Option<u64>) -> Result<Snapshot> {
        let latest = self.latest();
        let version = version.unwrap_or(latest);
        if version > latest {
            return Err(format!("Version {version} does not exist. The latest version is {latest}"));
        }
        let mut fields: Vec<(String, DataType)> = vec![];
        let mut files: Vec<DeltaFile> = vec![];
        for action in self.commits[..=version as usize].iter().flatten() {
            if let Some(p) = action.get("protocol") {
                // Version 3 names its features. Only this one changes nothing for a reader like ours.
                let features = p["readerFeatures"].as_array().cloned().unwrap_or_default();
                let unknown = features.iter().filter_map(|f| f.as_str()).find(|f| *f != "timestampNtz");
                let v = p["minReaderVersion"].as_u64().unwrap_or(1);
                if let Some(f) = unknown {
                    return Err(format!("This Delta table needs the reader feature {f}, which is not supported"));
                }
                if v == 2 || v > 3 {
                    return Err(format!("This Delta table needs reader version {v}, which is not supported"));
                }
            }
            if let Some(m) = action.get("metaData") {
                let schema: Json = serde_json::from_str(m["schemaString"].as_str().unwrap_or(""))
                    .map_err(|e| format!("Delta schema is not valid: {e}"))?;
                if m["partitionColumns"].as_array().is_some_and(|p| !p.is_empty()) {
                    return Err("Partitioned Delta tables are not supported".into());
                }
                fields = schema["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| Some((f["name"].as_str()?.to_string(), field_type(&f["type"])?)))
                    .collect();
            }
            if let Some(r) = action.get("remove") {
                let path = decode_path(r["path"].as_str().unwrap_or(""));
                files.retain(|f| f.path != path);
            }
            if let Some(a) = action.get("add") {
                let path = decode_path(a["path"].as_str().ok_or("Delta add action has no path")?);
                let s: Json = a["stats"].as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Json::Null);
                let rows = s["numRecords"].as_u64();
                let stats = fields
                    .iter()
                    .map(|(name, ty)| {
                        let st = Stats {
                            min: stat(s["minValues"].get(name), *ty, false),
                            max: stat(s["maxValues"].get(name), *ty, true),
                            nulls: s["nullCount"].get(name).and_then(|n| n.as_u64()),
                            rows: rows.unwrap_or(0),
                        };
                        (name.clone(), st)
                    })
                    .collect();
                files.retain(|f| f.path != path);
                files.push(DeltaFile { path, size: a["size"].as_u64().unwrap_or(0), rows, stats });
            }
        }
        if fields.is_empty() {
            return Err("The Delta log has no schema".into());
        }
        Ok(Snapshot { version, fields, files })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> DeltaLog {
        let schema = r#"{\"type\":\"struct\",\"fields\":[{\"name\":\"id\",\"type\":\"long\"}]}"#;
        DeltaLog::parse(&[
            format!("{{\"protocol\":{{\"minReaderVersion\":1}}}}\n{{\"metaData\":{{\"schemaString\":\"{schema}\",\"partitionColumns\":[]}}}}\n{{\"add\":{{\"path\":\"a%20b.parquet\",\"size\":10,\"stats\":\"{{\\\"numRecords\\\":3,\\\"minValues\\\":{{\\\"id\\\":1}},\\\"maxValues\\\":{{\\\"id\\\":9}}}}\"}}}}"),
            "{\"remove\":{\"path\":\"a%20b.parquet\"}}\n{\"add\":{\"path\":\"c.parquet\",\"size\":5}}".into(),
        ]).unwrap()
    }

    #[test]
    fn time_travel_replays_adds_and_removes() {
        let v0 = log().snapshot(Some(0)).unwrap();
        assert_eq!(v0.files[0].path, "a b.parquet");
        assert_eq!(v0.files[0].stats["id"].max, Some(Value::Int(9)));
        let v1 = log().snapshot(None).unwrap();
        assert_eq!((v1.files.len(), v1.files[0].path.as_str()), (1, "c.parquet"));
        assert!(log().snapshot(Some(2)).unwrap_err().contains("latest version is 1"));
    }
}
