//! Benchmark metrics, target evaluation, and deterministic ASCII/Markdown/JSON
//! rendering for `ba-bench`.
//!
//! A metric is a measured value with an optional ceiling/floor, set where it is
//! measured. Rendering never includes timestamps or host paths so a run is
//! comparable between hosts.

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    /// Measured must be less than or equal to the target.
    AtMost,
    /// Measured must be greater than or equal to the target.
    AtLeast,
}

impl Comparison {
    pub fn symbol(self) -> &'static str {
        match self {
            Comparison::AtMost => "<=",
            Comparison::AtLeast => ">=",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Ms,
    Us,
    Bytes,
    Count,
    Bool,
}

impl Unit {
    pub fn as_str(self) -> &'static str {
        match self {
            Unit::Ms => "ms",
            Unit::Us => "us",
            Unit::Bytes => "bytes",
            Unit::Count => "count",
            Unit::Bool => "bool",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Fail,
    /// Measured, but no target from the rewrite plan.
    Info,
    /// Not measured (missing GPU/scene/feature).
    Skip,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::Info => "-",
            Status::Skip => "SKIP",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Metric {
    pub scene: &'static str,
    pub name: &'static str,
    pub value: Option<f64>,
    pub unit: Unit,
    pub target: Option<f64>,
    pub comparison: Comparison,
    pub note: Option<String>,
    /// Raw timed observations behind `value`, in collection order (empty for
    /// single-shot metrics). Reported distributions use the samples after the
    /// first `warmup_excluded` entries.
    pub samples: Vec<f64>,
    pub warmup_excluded: usize,
}

/// Nearest-rank percentile of `samples` (p in 0..=100): the smallest sample at
/// or above the p-th percentile position. None for an empty distribution.
pub fn percentile_nearest_rank(samples: &[f64], p: f64) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<f64> = samples.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let rank = (p / 100.0 * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    Some(sorted[index])
}

impl Metric {
    pub fn new(scene: &'static str, name: &'static str, value: f64, unit: Unit) -> Self {
        Self {
            scene,
            name,
            value: Some(value),
            unit,
            target: None,
            comparison: Comparison::AtMost,
            note: None,
            samples: Vec::new(),
            warmup_excluded: 0,
        }
    }

    /// Attach the raw observations behind this metric. `warmup_excluded`
    /// leading samples are recorded in the report but left out of the
    /// distribution statistics (p50/p95/n).
    pub fn with_samples(mut self, samples: Vec<f64>, warmup_excluded: usize) -> Self {
        self.samples = samples;
        self.warmup_excluded = warmup_excluded.min(self.samples.len());
        self
    }

    /// The distribution sample set (raw observations minus the recorded warm-up).
    pub fn distribution_samples(&self) -> &[f64] {
        if self.warmup_excluded >= self.samples.len() {
            &[]
        } else {
            &self.samples[self.warmup_excluded..]
        }
    }

    /// Nearest-rank p50 of the distribution, or the single measured value.
    pub fn p50(&self) -> Option<f64> {
        percentile_nearest_rank(self.distribution_samples(), 50.0).or(self.value)
    }

    /// Nearest-rank p95 of the distribution, or the single measured value.
    pub fn p95(&self) -> Option<f64> {
        percentile_nearest_rank(self.distribution_samples(), 95.0).or(self.value)
    }

    pub fn ms(scene: &'static str, name: &'static str, value: f64) -> Self {
        Self::new(scene, name, value, Unit::Ms)
    }

    pub fn us(scene: &'static str, name: &'static str, value: f64) -> Self {
        Self::new(scene, name, value, Unit::Us)
    }

    pub fn bytes(scene: &'static str, name: &'static str, value: f64) -> Self {
        Self::new(scene, name, value, Unit::Bytes)
    }

    pub fn count(scene: &'static str, name: &'static str, value: f64) -> Self {
        Self::new(scene, name, value, Unit::Count)
    }

    pub fn boolean(scene: &'static str, name: &'static str, value: bool) -> Self {
        Self::new(scene, name, if value { 1.0 } else { 0.0 }, Unit::Bool)
    }

    /// Attach a hard ceiling/floor from the rewrite plan.
    pub fn target(mut self, target: f64, comparison: Comparison) -> Self {
        self.target = Some(target);
        self.comparison = comparison;
        self
    }

    pub fn at_most(self, target: f64) -> Self {
        self.target(target, Comparison::AtMost)
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    pub fn skipped(scene: &'static str, name: &'static str, note: impl Into<String>) -> Self {
        Self {
            scene,
            name,
            value: None,
            unit: Unit::Count,
            target: None,
            comparison: Comparison::AtMost,
            note: Some(note.into()),
            samples: Vec::new(),
            warmup_excluded: 0,
        }
    }

    pub fn status(&self) -> Status {
        let Some(value) = self.value else {
            return Status::Skip;
        };
        let Some(target) = self.target else {
            return Status::Info;
        };
        let ok = match self.comparison {
            Comparison::AtMost => value <= target,
            Comparison::AtLeast => value >= target,
        };
        if ok { Status::Pass } else { Status::Fail }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub blender_version: String,
    pub gpu: Value,
    pub config: Value,
    pub metrics: Vec<Metric>,
    pub notes: Vec<String>,
    /// Environment the run was measured in: Baku commit/build, OS/architecture,
    /// CPU/GPU identity, scene digest, seed/settings and measurement source.
    /// Unknown resource measurements stay explicit there, never zero-filled.
    pub environment: Value,
}

impl Report {
    pub fn add(&mut self, metric: Metric) {
        self.metrics.push(metric);
    }

    pub fn note(&mut self, note: impl Into<String>) {
        self.notes.push(note.into());
    }

    pub fn failures(&self) -> usize {
        self.metrics
            .iter()
            .filter(|m| m.status() == Status::Fail)
            .count()
    }

    pub fn skipped(&self) -> usize {
        self.metrics
            .iter()
            .filter(|m| m.status() == Status::Skip)
            .count()
    }

    /// Deterministic ASCII table used by the terminal output.
    pub fn ascii_table(&self) -> String {
        let mut rows: Vec<[String; 5]> = Vec::with_capacity(self.metrics.len());
        for m in &self.metrics {
            rows.push([
                m.scene.to_string(),
                m.name.to_string(),
                m.value
                    .map(|v| format_value(m.unit, v))
                    .unwrap_or_else(|| "-".to_string()),
                match (m.target, m.comparison) {
                    (Some(t), c) => format!("{} {}", c.symbol(), format_value(m.unit, t)),
                    _ => "-".to_string(),
                },
                m.status().label().to_string(),
            ]);
        }

        let headers = ["scene", "metric", "measured", "target", "status"];
        let mut widths = [0usize; 5];
        for (i, h) in headers.iter().enumerate() {
            widths[i] = h.len();
        }
        for row in &rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell.len());
            }
        }

        let mut out = String::new();
        out.push_str(
            format!(
                "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}",
                headers[0],
                headers[1],
                headers[2],
                headers[3],
                headers[4],
                w0 = widths[0],
                w1 = widths[1],
                w2 = widths[2],
                w3 = widths[3],
                w4 = widths[4],
            )
            .trim_end(),
        );
        out.push('\n');
        out.push_str(&"-".repeat(widths.iter().sum::<usize>() + 8));
        out.push('\n');
        for row in &rows {
            out.push_str(
                format!(
                    "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}",
                    row[0],
                    row[1],
                    row[2],
                    row[3],
                    row[4],
                    w0 = widths[0],
                    w1 = widths[1],
                    w2 = widths[2],
                    w3 = widths[3],
                    w4 = widths[4],
                )
                .trim_end(),
            );
            out.push('\n');
        }
        if !self.notes.is_empty() {
            out.push('\n');
            for note in &self.notes {
                out.push_str(&format!("* {note}\n"));
            }
        }
        out
    }

    /// Markdown table for pasting into docs or a PR.
    pub fn markdown_table(&self) -> String {
        let mut out = String::from("| Scene | Metric | Measured | Target | Status |\n");
        out.push_str("| --- | --- | --- | ---: | --- |\n");
        for m in &self.metrics {
            out.push_str(&format!(
                "| {} | `{}` | {} | {} | {} |\n",
                m.scene,
                m.name,
                m.value
                    .map(|v| format_value(m.unit, v))
                    .unwrap_or_else(|| "-".to_string()),
                match (m.target, m.comparison) {
                    (Some(t), c) => format!("{} {}", c.symbol(), format_value(m.unit, t)),
                    _ => "-".to_string(),
                },
                m.status().label(),
            ));
        }
        out
    }

    pub fn to_json(&self) -> Value {
        let metrics: Vec<Value> = self
            .metrics
            .iter()
            .map(|m| {
                let distribution = m.distribution_samples();
                json!({
                    "scene": m.scene,
                    "metric": m.name,
                    "measured": m.value,
                    "unit": m.unit.as_str(),
                    "target": m.target,
                    "comparison": m.comparison.symbol(),
                    "status": m.status().label().to_ascii_lowercase(),
                    "note": m.note,
                    "samples": m.samples,
                    "warmup_excluded": m.warmup_excluded,
                    "n": distribution.len(),
                    "p50": m.p50(),
                    "p95": m.p95(),
                })
            })
            .collect();
        json!({
            "tool": "ba-bench",
            "blender_version": self.blender_version,
            "gpu": self.gpu,
            "config": self.config,
            "environment": self.environment,
            "metrics": metrics,
            "failures": self.failures(),
            "skipped": self.skipped(),
            "notes": self.notes,
        })
    }

    /// Rebuild a report from a `to_json` document (for `--compare`). Metric
    /// names come back as leaked strings; statuses recompute from targets.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let text = |v: &Value| {
            v.as_str()
                .ok_or_else(|| "expected a string field".to_string())
                .map(|s| s.to_string())
        };
        let mut report = Report {
            blender_version: value["blender_version"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            gpu: value["gpu"].clone(),
            config: value["config"].clone(),
            environment: value["environment"].clone(),
            notes: value["notes"]
                .as_array()
                .map(|notes| {
                    notes
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            ..Default::default()
        };
        for entry in value["metrics"]
            .as_array()
            .ok_or("report has no metrics array")?
        {
            let scene: &'static str = Box::leak(text(&entry["scene"])?.into_boxed_str());
            let name: &'static str = Box::leak(text(&entry["metric"])?.into_boxed_str());
            let unit = match entry["unit"].as_str() {
                Some("ms") => Unit::Ms,
                Some("us") => Unit::Us,
                Some("bytes") => Unit::Bytes,
                Some("bool") => Unit::Bool,
                _ => Unit::Count,
            };
            let samples: Vec<f64> = entry["samples"]
                .as_array()
                .map(|items| items.iter().filter_map(Value::as_f64).collect::<Vec<f64>>())
                .unwrap_or_default();
            let warmup_excluded = entry["warmup_excluded"].as_u64().unwrap_or(0) as usize;
            let value = entry["measured"].as_f64().or_else(|| {
                let metric = Metric {
                    scene,
                    name,
                    value: None,
                    unit,
                    target: None,
                    comparison: Comparison::AtMost,
                    note: None,
                    samples: samples.clone(),
                    warmup_excluded,
                };
                metric.p50()
            });
            let mut metric = match value {
                Some(v) => Metric::new(scene, name, v, unit).with_samples(samples, warmup_excluded),
                None => Metric::skipped(scene, name, entry["note"].as_str().unwrap_or("")),
            };
            if let Some(target) = entry["target"].as_f64() {
                let comparison = if entry["comparison"].as_str() == Some(">=") {
                    Comparison::AtLeast
                } else {
                    Comparison::AtMost
                };
                metric = metric.target(target, comparison);
            }
            if let Some(note) = entry["note"].as_str() {
                metric = metric.with_note(note.to_string());
            }
            report.metrics.push(metric);
        }
        Ok(report)
    }
}

/// Compare a candidate report against a hardware-matched baseline.
///
/// Correctness gates first: a candidate with any failing metric, or a scene
/// digest that differs from the baseline's, is rejected as invalid — no
/// timing comparison is produced. Otherwise the comparison is informational
/// (no universal time target is applied), per shared metric, with p50 deltas.
pub fn compare_reports(baseline: &Report, candidate: &Report) -> Result<Value, String> {
    if candidate.failures() > 0 {
        return Err(format!(
            "candidate has {} failing correctness gate(s); timing comparison invalid",
            candidate.failures()
        ));
    }
    fn scene_digest(report: &Report) -> Option<&str> {
        report
            .environment
            .get("scene_digest")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
    }
    if let (Some(a), Some(b)) = (scene_digest(baseline), scene_digest(candidate))
        && a != b
    {
        return Err(format!(
            "scene digest differs (baseline {a}, candidate {b}); workloads are not comparable"
        ));
    }
    let mut warnings = Vec::new();
    for key in ["os", "arch"] {
        let a = baseline.environment.get(key).and_then(Value::as_str);
        let b = candidate.environment.get(key).and_then(Value::as_str);
        if a.is_some() && b.is_some() && a != b {
            warnings.push(format!(
                "{key} differs ({a:?} vs {b:?}); hardware groups should stay separate"
            ));
        }
    }
    let mut comparisons = Vec::new();
    for metric in &candidate.metrics {
        let Some(candidate_p50) = metric.p50() else {
            continue;
        };
        let Some(base) = baseline
            .metrics
            .iter()
            .find(|m| m.scene == metric.scene && m.name == metric.name)
        else {
            continue;
        };
        let Some(baseline_p50) = base.p50() else {
            continue;
        };
        let delta_pct = if baseline_p50 != 0.0 {
            (candidate_p50 - baseline_p50) / baseline_p50 * 100.0
        } else {
            0.0
        };
        comparisons.push(json!({
            "scene": metric.scene,
            "metric": metric.name,
            "unit": metric.unit.as_str(),
            "baseline_p50": baseline_p50,
            "candidate_p50": candidate_p50,
            "baseline_p95": base.p95(),
            "candidate_p95": metric.p95(),
            "delta_pct": round3(delta_pct),
            "baseline_status": base.status().label().to_ascii_lowercase(),
            "candidate_status": metric.status().label().to_ascii_lowercase(),
        }));
    }
    Ok(json!({
        "tool": "ba-bench-compare",
        "informational": true,
        "comparisons": comparisons,
        "warnings": warnings,
    }))
}

pub fn format_value(unit: Unit, v: f64) -> String {
    match unit {
        Unit::Ms => {
            if v < 1.0 {
                format!("{v:.3} ms")
            } else if v < 100.0 {
                format!("{v:.2} ms")
            } else {
                format!("{v:.1} ms")
            }
        }
        Unit::Us => {
            if v < 10.0 {
                format!("{v:.2} us")
            } else {
                format!("{v:.1} us")
            }
        }
        Unit::Bytes => format_bytes(v),
        Unit::Count => format!("{}", v.round() as i64),
        Unit::Bool => {
            if v >= 0.5 {
                "yes".to_string()
            } else {
                "no".to_string()
            }
        }
    }
}

pub fn format_bytes(v: f64) -> String {
    if v >= 1024.0 * 1024.0 {
        format!("{:.2} MB", v / (1024.0 * 1024.0))
    } else if v >= 1024.0 {
        format!("{:.1} KB", v / 1024.0)
    } else {
        format!("{} B", v.round() as i64)
    }
}

pub fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Report {
        let mut report = Report {
            blender_version: "5.3.0".into(),
            gpu: json!({"backend": "VULKAN"}),
            config: json!({"heavy": false}),
            ..Default::default()
        };
        report.add(Metric::ms("init", "init_no_gpu", 159.28).at_most(250.0));
        report.add(Metric::us("toy", "prop_set", 0.43).at_most(1.0));
        report.add(Metric::ms("scene", "preview_full", 1024.0).at_most(1000.0));
        report.add(Metric::bytes("scene", "inspect_bytes", 22_100.0));
        report.add(Metric::skipped("scene", "cycles", "no GPU"));
        report
    }

    #[test]
    fn statuses_follow_targets() {
        let report = sample();
        let statuses: Vec<Status> = report.metrics.iter().map(Metric::status).collect();
        assert_eq!(
            statuses,
            vec![
                Status::Pass,
                Status::Pass,
                Status::Fail,
                Status::Info,
                Status::Skip
            ]
        );
        assert_eq!(report.failures(), 1);
        assert_eq!(report.skipped(), 1);
    }

    #[test]
    fn table_is_aligned_and_deterministic() {
        let report = sample();
        let a = report.ascii_table();
        let b = report.ascii_table();
        assert_eq!(a, b);
        let lines: Vec<&str> = a.lines().collect();
        assert!(lines[0].starts_with("scene"));
        assert!(lines[1].starts_with("---"));
        assert!(a.contains("init_no_gpu"));
        assert!(a.contains("PASS"));
        assert!(a.contains("FAIL"));
        assert!(a.contains("SKIP"));
        for line in &lines[2..7] {
            assert!(line.len() <= lines[0].len());
        }
    }

    #[test]
    fn markdown_table_wraps_metric_names() {
        let report = sample();
        let md = report.markdown_table();
        assert!(md.starts_with("| Scene | Metric |"));
        assert!(md.contains("| init | `init_no_gpu` |"));
        assert!(md.contains("| FAIL |"));
    }

    #[test]
    fn json_report_has_stable_shape() {
        let report = sample();
        let value = report.to_json();
        assert_eq!(value["tool"], "ba-bench");
        assert_eq!(value["blender_version"], "5.3.0");
        assert_eq!(value["failures"], 1);
        assert_eq!(value["skipped"], 1);
        assert_eq!(value["metrics"].as_array().unwrap().len(), 5);
        assert_eq!(value["metrics"][0]["status"], "pass");
        assert_eq!(value["metrics"][2]["status"], "fail");
        assert_eq!(value["metrics"][3]["target"], Value::Null);
        assert_eq!(value["metrics"][4]["status"], "skip");
        assert_eq!(value["metrics"][1]["unit"], "us");
    }

    #[test]
    fn value_formatting_adapts_to_magnitude() {
        assert_eq!(format_value(Unit::Ms, 0.431), "0.431 ms");
        assert_eq!(format_value(Unit::Ms, 19.8), "19.80 ms");
        assert_eq!(format_value(Unit::Ms, 1024.0), "1024.0 ms");
        assert_eq!(format_value(Unit::Us, 0.43), "0.43 us");
        assert_eq!(format_value(Unit::Bytes, 22_100.0), "21.6 KB");
        assert_eq!(format_value(Unit::Count, 122.0), "122");
        assert_eq!(format_value(Unit::Bool, 1.0), "yes");
        assert_eq!(format_value(Unit::Bool, 0.0), "no");
        assert_eq!(round3(1.23456), 1.235);
    }

    #[test]
    fn nearest_rank_percentiles_and_warmup_exclusion() {
        assert_eq!(percentile_nearest_rank(&[], 50.0), None);
        assert_eq!(percentile_nearest_rank(&[5.0], 95.0), Some(5.0));
        let samples = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        assert_eq!(percentile_nearest_rank(&samples, 50.0), Some(5.0));
        assert_eq!(percentile_nearest_rank(&samples, 95.0), Some(10.0));
        assert_eq!(percentile_nearest_rank(&samples, 100.0), Some(10.0));
        assert_eq!(percentile_nearest_rank(&samples, 0.0), Some(1.0));

        let metric = Metric::ms("s", "m", 5.0).with_samples(
            vec![100.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0],
            1,
        );
        assert_eq!(metric.distribution_samples().len(), 10);
        assert_eq!(metric.p50(), Some(5.0), "warm-up sample excluded from p50");
        assert_eq!(metric.p95(), Some(10.0));

        let mut one = Report::default();
        one.add(Metric::ms("s", "m", 5.0).with_samples(vec![100.0, 1.0, 9.0], 1));
        let json = one.to_json()["metrics"][0].clone();
        assert_eq!(json["n"], 2);
        assert_eq!(json["warmup_excluded"], 1);
        assert_eq!(json["samples"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn compare_rejects_correctness_failure_and_digest_mismatch() {
        let mut baseline = sample();
        baseline.environment = json!({"scene_digest": "abc", "os": "linux"});
        let mut candidate = sample();
        candidate.environment = json!({"scene_digest": "abc", "os": "linux"});
        let compared = compare_reports(&baseline, &candidate).unwrap();
        assert_eq!(compared["informational"], true);
        assert!(!compared["comparisons"].as_array().unwrap().is_empty());

        // The sample report carries one failing metric: as a candidate it is
        // rejected outright instead of producing a timing comparison.
        assert!(compare_reports(&baseline, &sample()).is_err());

        candidate.environment = json!({"scene_digest": "different", "os": "linux"});
        candidate.metrics.retain(|m| m.status() != Status::Fail);
        let err = compare_reports(&baseline, &candidate).unwrap_err();
        assert!(err.contains("scene digest differs"), "{err}");
    }

    #[test]
    fn from_json_round_trips_metrics_and_samples() {
        let mut report = sample();
        report.metrics[0] = Metric::ms("init", "init_no_gpu", 150.0)
            .at_most(250.0)
            .with_samples(vec![140.0, 150.0, 160.0], 0);
        let json = report.to_json();
        let back = Report::from_json(&json).unwrap();
        assert_eq!(back.metrics[0].name, "init_no_gpu");
        assert_eq!(back.metrics[0].value, Some(150.0));
        assert_eq!(back.metrics[0].samples, vec![140.0, 150.0, 160.0]);
        assert_eq!(back.metrics[0].status(), Status::Pass);
        assert_eq!(back.failures(), 1, "targets survive the round trip");
    }

    #[test]
    fn at_least_comparison_works() {
        let m = Metric::count("x", "frames", 16.0).target(16.0, Comparison::AtLeast);
        assert_eq!(m.status(), Status::Pass);
        let m = Metric::count("x", "frames", 15.0).target(16.0, Comparison::AtLeast);
        assert_eq!(m.status(), Status::Fail);
    }
}
