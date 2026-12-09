//! Prometheus node_exporter model — text exposition format parser,
//! metric/label model, and /proc//sys collector registry.

use std::collections::BTreeMap;

/// Metric type per OpenMetrics/Prometheus conventions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetricType {
    Counter,
    Gauge,
    Histogram,
    Summary,
    /// `untyped`.
    #[default]
    Untyped,
    /// `gaugehistogram`/`stateset`/`info` (OpenMetrics extras).
    Info,
    Stateset,
    Unknown,
}

impl MetricType {
    pub fn parse(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "counter" => Self::Counter,
            "gauge" => Self::Gauge,
            "histogram" => Self::Histogram,
            "summary" => Self::Summary,
            "untyped" => Self::Untyped,
            "info" => Self::Info,
            "stateset" => Self::Stateset,
            _ => Self::Unknown,
        }
    }
    /// Does this type produce `_total`/`_sum`/`_count`/`_bucket` suffixes?
    pub fn is_composite(self) -> bool {
        matches!(self, Self::Histogram | Self::Summary)
    }
}

/// One sample: labels + value (+ optional timestamp).
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// Sorted label pairs.
    pub labels: BTreeMap<String, String>,
    pub value: f64,
    /// Optional explicit timestamp (ms since epoch).
    pub timestamp_ms: Option<i64>,
}

/// A metric family: name + type + HELP/UNIT + samples.
#[derive(Debug, Clone, Default)]
pub struct MetricFamily {
    pub name: String,
    pub help: Option<String>,
    pub metric_type: MetricType,
    pub unit: Option<String>,
    pub samples: Vec<Sample>,
}

impl MetricFamily {
    /// All samples whose metric name equals this family's.
    pub fn series(&self) -> Vec<&Sample> {
        self.samples.iter().collect()
    }
    /// Sum of sample values (for gauges like meminfo totals is NOT
    /// meaningful — caller decides).
    pub fn sum(&self) -> f64 {
        self.samples.iter().map(|s| s.value).sum()
    }
}

/// Exposition parse error.
#[derive(Debug, Clone, PartialEq)]
pub enum ExpositionError {
    BadLine { line: usize, text: String },
    BadLabels { line: usize },
    BadValue { line: usize, text: String },
}

/// Parse Prometheus text exposition format.
pub fn parse_exposition(text: &str) -> Result<Vec<MetricFamily>, ExpositionError> {
    let mut families: Vec<MetricFamily> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    for (i, raw) in text.lines().enumerate() {
        let line_no = i + 1;
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("# HELP ") {
            let (name, help) = rest.split_once(' ').unwrap_or((rest, ""));
            let fam = get_or_create(&mut families, &mut index, name);
            fam.help = Some(help.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("# TYPE ") {
            let mut parts = rest.splitn(2, ' ');
            let name = parts.next().unwrap_or("");
            let ty = parts.next().unwrap_or("");
            let fam = get_or_create(&mut families, &mut index, name);
            fam.metric_type = MetricType::parse(ty);
            continue;
        }
        if let Some(rest) = line.strip_prefix("# UNIT ") {
            let (name, unit) = rest.split_once(' ').unwrap_or((rest, ""));
            let fam = get_or_create(&mut families, &mut index, name);
            fam.unit = Some(unit.to_string());
            continue;
        }
        if line.starts_with('#') {
            continue; // EOF marker etc.
        }
        // metric line: name{labels} value [timestamp]
        let (name_part, labels_part, rest) = split_metric_line(line);
        let (labels, after_labels) = match labels_part {
            Some(lp) => (
                parse_labels(lp).map_err(|_| ExpositionError::BadLabels { line: line_no })?,
                &rest[rest.len() - rest.trim_start().len()..],
            ),
            None => (BTreeMap::new(), rest),
        };
        let _ = after_labels;
        // rest begins after '}' — find value start
        let value_str = extract_value(rest).ok_or_else(|| ExpositionError::BadValue {
            line: line_no,
            text: line.to_string(),
        })?;
        let value: f64 = value_str.parse().map_err(|_| ExpositionError::BadValue {
            line: line_no,
            text: value_str.to_string(),
        })?;
        // timestamp?
        let ts = extract_timestamp(rest).and_then(|t| t.parse::<i64>().ok());
        // family name = metric name minus suffixes? Keep full name as key
        // but group _total/_sum/_count/_bucket under base for histograms.
        let fam_name = base_name(&name_part);
        let fam = get_or_create(&mut families, &mut index, &fam_name);
        fam.samples.push(Sample {
            labels,
            value,
            timestamp_ms: ts,
        });
    }
    Ok(families)
}

fn get_or_create<'a>(
    fams: &'a mut Vec<MetricFamily>,
    index: &mut BTreeMap<String, usize>,
    name: &str,
) -> &'a mut MetricFamily {
    if let Some(&i) = index.get(name) {
        return &mut fams[i];
    }
    fams.push(MetricFamily {
        name: name.to_string(),
        ..Default::default()
    });
    index.insert(name.to_string(), fams.len() - 1);
    fams.last_mut().unwrap()
}

/// Split `name{...} rest` → (name, Option<labels>, rest-after-labels-or-name).
fn split_metric_line(line: &str) -> (String, Option<&str>, &str) {
    if let Some(brace) = line.find('{') {
        let name = line[..brace].to_string();
        // find matching '}'
        let mut depth = 0;
        for (i, c) in line[brace..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        let labels = &line[brace + 1..brace + i];
                        let rest = &line[brace + i + 1..];
                        return (name, Some(labels), rest);
                    }
                }
                _ => {}
            }
        }
        (name, None, "")
    } else {
        // name value [ts]
        let mut it = line.splitn(2, char::is_whitespace);
        let name = it.next().unwrap_or("").to_string();
        let rest = it.next().unwrap_or("");
        (name, None, rest)
    }
}

/// Parse `{a="b",c="d"}` inner content.
fn parse_labels(s: &str) -> Result<BTreeMap<String, String>, ()> {
    let mut map = BTreeMap::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // skip ws/commas
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(());
        }
        let key = s[start..i].trim().to_string();
        i += 1; // '='
        if i >= bytes.len() || bytes[i] != b'"' {
            return Err(());
        }
        i += 1;
        let mut val = String::new();
        while i < bytes.len() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() => {
                    let c = bytes[i + 1];
                    val.push(match c {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'\\' => '\\',
                        b'"' => '"',
                        other => other as char,
                    });
                    i += 2;
                }
                b'"' => {
                    i += 1;
                    break;
                }
                c => {
                    val.push(c as char);
                    i += 1;
                }
            }
        }
        map.insert(key, val);
    }
    Ok(map)
}

/// Value token = first whitespace-separated field of rest.
fn extract_value(rest: &str) -> Option<&str> {
    rest.split_whitespace().next()
}

/// Timestamp = second whitespace field.
fn extract_timestamp(rest: &str) -> Option<&str> {
    let mut it = rest.split_whitespace();
    it.next()?; // value
    it.next()
}

/// Histogram/summary suffixes stripped for family grouping.
fn base_name(metric: &str) -> String {
    // `_total` is kept: it's part of the counter naming convention,
    // not a composite-sample suffix.
    for suf in ["_bucket", "_sum", "_count", "_created"] {
        if let Some(base) = metric.strip_suffix(suf) {
            // only strip if base is nonempty and looks like a base name
            if !base.is_empty() {
                return base.to_string();
            }
        }
    }
    metric.to_string()
}

/// Serialize a family back to exposition text (round-trip helper).
pub fn render_family(fam: &MetricFamily) -> String {
    let mut out = String::new();
    if let Some(h) = &fam.help {
        out.push_str(&format!("# HELP {} {}\n", fam.name, h));
    }
    let ty = match fam.metric_type {
        MetricType::Counter => "counter",
        MetricType::Gauge => "gauge",
        MetricType::Histogram => "histogram",
        MetricType::Summary => "summary",
        MetricType::Untyped => "untyped",
        MetricType::Info => "info",
        MetricType::Stateset => "stateset",
        MetricType::Unknown => "unknown",
    };
    out.push_str(&format!("# TYPE {} {}\n", fam.name, ty));
    for s in &fam.samples {
        out.push_str(&fam.name);
        if !s.labels.is_empty() {
            out.push('{');
            let pairs: Vec<String> = s
                .labels
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{k}=\"{}\"",
                        v.replace('\\', "\\\\")
                            .replace('"', "\\\"")
                            .replace('\n', "\\n")
                    )
                })
                .collect();
            out.push_str(&pairs.join(","));
            out.push('}');
        }
        out.push_str(&format!(" {}", s.value));
        if let Some(ts) = s.timestamp_ms {
            out.push_str(&format!(" {ts}"));
        }
        out.push('\n');
    }
    out
}

// ---------- collectors ----------

/// A collector produces metric families from the system.
pub trait Collector {
    /// Collector name (e.g. "cpu", "meminfo", "filesystem").
    fn name(&self) -> &str;
    /// Collect families.
    fn collect(&self) -> Vec<MetricFamily>;
}

/// Registry of enabled collectors.
#[derive(Default)]
pub struct Registry {
    pub collectors: Vec<Box<dyn Collector>>,
}

impl Registry {
    pub fn add(&mut self, c: Box<dyn Collector>) {
        self.collectors.push(c);
    }
    /// Run all collectors, merging families by name.
    pub fn gather(&self) -> Vec<MetricFamily> {
        let mut out: Vec<MetricFamily> = Vec::new();
        let mut index: BTreeMap<String, usize> = BTreeMap::new();
        for c in &self.collectors {
            for fam in c.collect().into_iter() {
                let i = *index.entry(fam.name.clone()).or_insert_with(|| {
                    out.push(MetricFamily::default());
                    out.len() - 1
                });
                let dst = &mut out[i];
                if dst.name.is_empty() {
                    dst.name = fam.name.clone();
                    dst.help = fam.help.clone();
                    dst.metric_type = fam.metric_type;
                }
                dst.samples.extend(fam.samples);
            }
        }
        out.retain(|f| !f.name.is_empty());
        out
    }
    /// Render full exposition.
    pub fn render(&self) -> String {
        self.gather().iter().map(render_family).collect()
    }
}

/// Simple gauge collector built from key/value pairs — used by tests
/// and simple /proc parsers.
pub struct KvCollector {
    pub name: String,
    pub prefix: String,
    pub gauges: Vec<(String, f64, BTreeMap<String, String>)>,
}

impl Collector for KvCollector {
    fn name(&self) -> &str {
        &self.name
    }
    fn collect(&self) -> Vec<MetricFamily> {
        let fam_name = format!("{}_{}", self.name, self.prefix);
        let samples = self
            .gauges
            .iter()
            .map(|(_suffix, v, labels)| Sample {
                labels: labels.clone(),
                value: *v,
                timestamp_ms: None,
            })
            .collect::<Vec<_>>();
        // split suffix into metric name? Keep as single family with labels.
        vec![MetricFamily {
            name: fam_name,
            metric_type: MetricType::Gauge,
            samples,
            ..Default::default()
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXP: &str = r#"# HELP node_cpu_seconds_total Seconds the CPUs spent in each mode.
# TYPE node_cpu_seconds_total counter
node_cpu_seconds_total{cpu="0",mode="idle"} 100.5 1699999999000
node_cpu_seconds_total{cpu="0",mode="user"} 50.25
node_cpu_seconds_total{cpu="1",mode="idle"} 200
node_memory_MemTotal_bytes 16777216000
node_memory_MemAvailable_bytes{foo="a,b"} 8e9
# EOF
"#;

    #[test]
    fn parses_exposition() {
        let fams = parse_exposition(EXP).unwrap();
        assert_eq!(fams.len(), 3);
        let cpu = fams
            .iter()
            .find(|f| f.name == "node_cpu_seconds_total")
            .unwrap();
        assert_eq!(cpu.metric_type, MetricType::Counter);
        assert_eq!(cpu.samples.len(), 3);
        assert_eq!(cpu.samples[0].value, 100.5);
        assert_eq!(cpu.samples[0].timestamp_ms, Some(1699999999000));
        assert_eq!(
            cpu.samples[0].labels.get("cpu").map(String::as_str),
            Some("0")
        );
        let mem = fams
            .iter()
            .find(|f| f.name == "node_memory_MemTotal_bytes")
            .unwrap();
        assert_eq!(mem.samples[0].value, 16777216000.0);
        // comma inside quoted label
        let mem2 = fams
            .iter()
            .find(|f| f.name == "node_memory_MemAvailable_bytes")
            .unwrap();
        assert_eq!(
            mem2.samples[0].labels.get("foo").map(String::as_str),
            Some("a,b")
        );
        assert_eq!(mem2.samples[0].value, 8e9);
    }

    #[test]
    fn histogram_grouping() {
        let text = "node_disk_io_time_seconds_total{device=\"sda\"} 1.5\nnode_disk_io_time_seconds_count{device=\"sda\"} 3\nnode_disk_io_time_seconds_sum{device=\"sda\"} 4.5\n";
        let fams = parse_exposition(text).unwrap();
        // _total is NOT stripped (it's a legit suffix in prom naming)
        // but _count/_sum group under node_disk_io_time_seconds
        assert!(fams
            .iter()
            .any(|f| f.name == "node_disk_io_time_seconds_total"));
        assert!(fams.iter().any(|f| f.name == "node_disk_io_time_seconds"));
    }

    #[test]
    fn label_escapes() {
        let text = "m{a=\"x\\ny\\\"z\",b=\"c\\\\d\"} 1\n";
        let fams = parse_exposition(text).unwrap();
        let s = &fams[0].samples[0];
        assert_eq!(s.labels.get("a").map(String::as_str), Some("x\ny\"z"));
        assert_eq!(s.labels.get("b").map(String::as_str), Some("c\\d"));
    }

    #[test]
    fn errors() {
        assert!(parse_exposition("m{bad} 1\n").is_err());
        assert!(parse_exposition("m notanumber\n").is_err());
        assert!(parse_exposition("m 1 2 3\n").is_ok()); // extra tokens ignored? value=1 ts=2
    }

    #[test]
    fn registry_merge() {
        struct C1;
        impl Collector for C1 {
            fn name(&self) -> &str {
                "c1"
            }
            fn collect(&self) -> Vec<MetricFamily> {
                vec![MetricFamily {
                    name: "m".into(),
                    metric_type: MetricType::Gauge,
                    samples: vec![Sample {
                        labels: BTreeMap::new(),
                        value: 1.0,
                        timestamp_ms: None,
                    }],
                    ..Default::default()
                }]
            }
        }
        struct C2;
        impl Collector for C2 {
            fn name(&self) -> &str {
                "c2"
            }
            fn collect(&self) -> Vec<MetricFamily> {
                vec![MetricFamily {
                    name: "m".into(),
                    metric_type: MetricType::Gauge,
                    samples: vec![Sample {
                        labels: BTreeMap::new(),
                        value: 2.0,
                        timestamp_ms: None,
                    }],
                    ..Default::default()
                }]
            }
        }
        let mut reg = Registry::default();
        reg.add(Box::new(C1));
        reg.add(Box::new(C2));
        let fams = reg.gather();
        assert_eq!(fams.len(), 1);
        assert_eq!(fams[0].samples.len(), 2);
        let rendered = reg.render();
        assert!(rendered.contains("# TYPE m gauge"));
        assert!(rendered.contains("m 1"));
        assert!(rendered.contains("m 2"));
    }

    #[test]
    fn render_roundtrip() {
        let fams = parse_exposition(EXP).unwrap();
        let cpu = fams
            .iter()
            .find(|f| f.name == "node_cpu_seconds_total")
            .unwrap();
        let rendered = render_family(cpu);
        assert!(rendered.contains("# HELP node_cpu_seconds_total"));
        assert!(rendered.contains("# TYPE node_cpu_seconds_total counter"));
        assert!(rendered.contains("cpu=\"0\",mode=\"idle\""));
    }
}
