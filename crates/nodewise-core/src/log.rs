//! One line per operation in `.nodewise/log.jsonl`: what ran, on what, how long, and how it ended.

use std::io::Write;

use anyhow::Result;

use crate::config::Project;

pub fn record(project: &Project, op: &str, detail: serde_json::Value) -> Result<()> {
    if crate::db::read_only() {
        return Ok(());
    }
    let dir = project.state_dir();
    std::fs::create_dir_all(&dir)?;
    let mut line = serde_json::json!({
        "at": now_iso(),
        "op": op,
    });
    if let (Some(obj), serde_json::Value::Object(d)) = (line.as_object_mut(), detail) {
        obj.extend(d);
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("log.jsonl"))?;
    writeln!(f, "{line}")?;
    Ok(())
}

/// The time now as `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC), without a date library.
pub fn now_iso() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_millis()
    )
}
