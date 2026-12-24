use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::selector::utc_date;

pub struct Ledger {
    dir: PathBuf,
    date: String,
    file: Option<File>,
}

impl Ledger {
    pub fn new(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir).with_context(|| format!("tworzenie {}", dir.display()))?;
        Ok(Ledger {
            dir,
            date: String::new(),
            file: None,
        })
    }

    pub fn write(&mut self, mut line: Value) -> Result<()> {
        let now = now_ms();
        line["ts_ms"] = Value::from(now as u64);
        let date = utc_date(now);
        if self.file.is_none() || date != self.date {
            let path = self.dir.join(format!("{date}.jsonl"));
            self.file = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .with_context(|| format!("zapis do {}", path.display()))?,
            );
            self.date = date;
        }
        if let Some(file) = &mut self.file {
            writeln!(file, "{line}")?;
        }
        Ok(())
    }

    pub fn history(&self) -> Vec<Value> {
        files(&self.dir)
            .iter()
            .filter_map(|p| fs::read_to_string(p).ok())
            .flat_map(|text| {
                text.lines()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect::<Vec<Value>>()
            })
            .collect()
    }

    pub fn today(&self) -> Vec<Value> {
        let path = self.dir.join(format!("{}.jsonl", utc_date(now_ms())));
        fs::read_to_string(path)
            .map(|text| {
                text.lines()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .map(|dir| {
            dir.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

pub fn last_pair(dir: &Path) -> Option<String> {
    files(dir).iter().rev().find_map(|path| {
        fs::read_to_string(path)
            .ok()?
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find_map(|v| {
                let key = match v["type"].as_str()? {
                    "switch" => "to",
                    "start" | "status" => "pair",
                    _ => return None,
                };
                v[key].as_str().map(str::to_owned)
            })
    })
}

pub fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_pair_comes_from_the_newest_switch_start_or_status() {
        let dir = std::env::temp_dir().join(format!("arbibot-last-pair-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(last_pair(&dir), None);
        fs::write(
            dir.join("2026-12-18.jsonl"),
            r#"{"type":"start","pair":"ARB/USDC"}"#,
        )
        .unwrap();
        let day = [
            r#"{"type":"status","pair":"ETH/USDC"}"#,
            r#"{"type":"switch","from":"ETH/USDC","to":"PEPE/USDC"}"#,
            r#"{"type":"review","current":"PEPE/USDC","best":"WLD/USDC"}"#,
            r#"{"type":"stat"#,
        ];
        fs::write(dir.join("2026-12-19.jsonl"), day.join("\n")).unwrap();
        assert_eq!(last_pair(&dir).as_deref(), Some("PEPE/USDC"));
        fs::write(dir.join("2026-12-20.jsonl"), r#"{"type":"stall"}"#).unwrap();
        assert_eq!(last_pair(&dir).as_deref(), Some("PEPE/USDC"));
        fs::remove_dir_all(dir).unwrap();
    }
}
