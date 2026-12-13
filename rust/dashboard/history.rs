use super::Capacity;
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::Path,
};

const POINTS: usize = 86_400;
const STEPS: [u64; 4] = [1, 7, 30, 365];
const MARKER: &str = r#"<script type="application/octet-stream" id="history-v1">"#;

// Unix seconds of first observation, count, then sums: CPU (0.01%),
// RAM, disk free, RX, TX (bytes), online players, rooms. The browser
// divides gauges by count, but keeps traffic totals. See dashboard.html.
pub(super) type Row = [u64; 9];
#[derive(Default, Clone)]
pub(super) struct History([VecDeque<Row>; 4]);

impl History {
    pub(super) fn record(&mut self, sample: Row) {
        let now = sample[0];
        // Ignore duplicate seconds (e.g. a quick restart) rather than counting
        // the same second twice. Recover from a wall clock correction.
        if self.0[0].back().is_some_and(|r| r[0] == now) {
            return;
        }
        for (rows, step) in self.0.iter_mut().zip(STEPS) {
            while rows.back().is_some_and(|r| r[0] > now) {
                rows.pop_back();
            }
            while rows
                .front()
                .is_some_and(|r| now - r[0] >= step * POINTS as u64)
            {
                rows.pop_front();
            }
            if let Some(last) = rows.back_mut()
                && last[0] / step == now / step
            {
                for (sum, value) in last[1..].iter_mut().zip(&sample[1..]) {
                    *sum = sum.saturating_add(*value);
                }
            } else {
                if rows.len() == POINTS {
                    rows.pop_front();
                }
                rows.push_back(sample);
            }
        }
    }

    pub(super) fn restore(path: &Path) -> Result<Self> {
        // Even a truncated or replaced report must not cause unbounded allocation.
        let mut html = String::new();
        File::open(path)?
            .take(36 * 1024 * 1024)
            .read_to_string(&mut html)?;
        let (_, data) = html
            .split_once(MARKER)
            .ok_or_else(|| anyhow::anyhow!("unknown report"))?;
        let (data, _) = data
            .split_once("</script>")
            .ok_or_else(|| anyhow::anyhow!("truncated report"))?;
        let mut history = Self::default();
        let mut lines = data.trim().lines();
        for (rows, step) in history.0.iter_mut().zip(STEPS) {
            let compressed = STANDARD.decode(lines.next().unwrap_or_default())?;
            let mut raw = Vec::new();
            let limit = POINTS * size_of::<Row>();
            GzDecoder::new(&compressed[..])
                .take(limit as u64 + 1)
                .read_to_end(&mut raw)?;
            ensure!(raw.len() <= limit && raw.len() % size_of::<Row>() == 0);
            for bytes in raw.chunks_exact(size_of::<Row>()) {
                let row: Row = std::array::from_fn(|i| {
                    u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap())
                });
                ensure!((1..=step).contains(&row[1]));
                ensure!(rows.back().is_none_or(|r| r[0] / step < row[0] / step));
                rows.push_back(row);
            }
        }
        ensure!(lines.next().is_none());
        Ok(history)
    }

    pub(super) fn publish(&self, path: &Path, endpoint: &str, capacity: Capacity) -> Result<()> {
        let tmp = path.with_file_name(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let mut out = BufWriter::new(File::create_new(&tmp)?);
        let write = || -> Result<()> {
            let (before, after) = include_str!("../dashboard.html")
                .split_once("<!--HISTORY-->")
                .unwrap();
            let endpoint = serde_json::to_string(endpoint)?.replace('<', "\\u003c");
            let latest = self.0[0].back().map_or(0, |row| row[0]);
            let page = before
                .replace("/*LATEST*/", &latest.to_string())
                .replace("/*CAPACITY*/", &serde_json::to_string(&capacity)?)
                .replace("/*ENDPOINT*/", &endpoint);
            writeln!(out, "{page}{MARKER}")?;
            for rows in &self.0 {
                // Independent blocks let the browser unpack only the selected range.
                let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
                let mut raw = BufWriter::with_capacity(64 * 1024, &mut gzip);
                for row in rows {
                    for value in row {
                        raw.write_all(&value.to_le_bytes())?;
                    }
                }
                raw.flush()?;
                drop(raw);
                writeln!(out, "{}", STANDARD.encode(gzip.finish()?))?;
            }
            write!(out, "</script>{after}")?;
            out.flush()?;
            out.get_ref().sync_all()?;
            drop(out);
            fs::rename(&tmp, path)?;
            Ok(())
        };
        let result = write();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(t: u64) -> Row {
        [t, 1, 2500, 100, 200, 7, 9, 2, 1]
    }

    #[test]
    fn exact_intervals_and_gaps() {
        let mut h = History::default();
        for t in 0..366 {
            h.record(sample(t));
        }
        for (rows, step) in h.0.iter().zip(STEPS) {
            assert_eq!(rows.len(), 366u64.div_ceil(step) as usize);
            assert_eq!(
                rows[0],
                [
                    0,
                    step,
                    2500 * step,
                    100 * step,
                    200 * step,
                    7 * step,
                    9 * step,
                    2 * step,
                    step
                ]
            );
            assert_eq!(rows.iter().map(|r| r[1]).sum::<u64>(), 366);
        }
        h.record(sample(365));
        h.record([368, 1, 7500, 200, 300, 8, 2, 0, 0]);
        assert_eq!(h.0[3][1], [365, 2, 10000, 300, 500, 15, 11, 2, 1]);
    }

    #[test]
    fn each_window_is_bounded_even_across_downtime() {
        for (i, step) in STEPS.into_iter().enumerate() {
            let mut h = History::default();
            for n in 0..=POINTS as u64 {
                h.record(sample(n * step));
            }
            assert_eq!(h.0[i].len(), POINTS);
            assert_eq!(h.0[i][0][0], step);
            assert!(h.0.iter().all(|r| r.len() <= POINTS));
            h.record(sample(2 * 365 * POINTS as u64));
            assert!(h.0.iter().all(|r| r.len() == 1));
        }
    }

    #[test]
    fn restart_preserves_partial_buckets_and_replaces_report() -> Result<()> {
        let file = std::env::temp_dir().join(format!("{}.html", uuid::Uuid::new_v4()));
        let mut h = History::default();
        h.record(sample(0));
        let capacity = Capacity {
            memory: 1024,
            disk: 4096,
        };
        h.publish(&file, "", capacity)?;
        let mut restored = History::restore(&file)?;
        restored.record(sample(2));
        restored.publish(&file, "wss://example.test/diagnostics", capacity)?;
        h.record(sample(2));
        assert_eq!(History::restore(&file)?.0, h.0);
        let html = fs::read_to_string(&file)?;
        assert!(html.contains("wss://example.test/diagnostics"));
        assert!(!html.contains("/*LATEST*/"));
        assert!(html.contains(&serde_json::to_string(&capacity)?));
        fs::write(&file, html.split_once(MARKER).unwrap().0)?;
        assert!(History::restore(&file).is_err());
        fs::remove_file(file)?;
        Ok(())
    }
}
