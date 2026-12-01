//! Custom accelerator probes, loaded from ~/.config/accelrun/probes.toml
//! (TOML subset parsed by hand — no serde) so new hardware needs no recompile.

use super::*;

pub struct CustomProbes;

struct CustomProbe {
    id: String,
    device_glob: String,
    mem_gib: u64,
    unified: bool,
}

/// Strip a trailing TOML comment: the first `#` outside a double-quoted
/// value ends the line. The subset only has simple values (quoted strings,
/// numbers, bools), so quote tracking is enough.
fn strip_inline_comment(line: &str) -> &str {
    let mut in_quote = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_quote = !in_quote,
            '#' if !in_quote => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Tiny TOML-subset parser: handles [[probe]] tables with id/device_glob/mem_gib/unified.
fn parse_probes(text: &str) -> Vec<CustomProbe> {
    let mut out = vec![];
    let mut cur: Option<CustomProbe> = None;
    for raw in text.lines() {
        let line = strip_inline_comment(raw.trim());
        if line == "[[probe]]" {
            if let Some(p) = cur.take() {
                out.push(p);
            }
            cur = Some(CustomProbe {
                id: String::new(),
                device_glob: String::new(),
                mem_gib: 0,
                unified: false,
            });
            continue;
        }
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if let Some(p) = cur.as_mut() {
                let k = k.trim();
                let v = v.trim().trim_matches('"');
                match k {
                    "id" => p.id = v.to_string(),
                    "device_glob" => p.device_glob = v.to_string(),
                    "mem_gib" => p.mem_gib = v.parse().unwrap_or(0),
                    "unified" => p.unified = v == "true",
                    _ => {}
                }
            }
        }
    }
    if let Some(p) = cur.take() {
        out.push(p);
    }
    out
}

impl CustomProbes {
    /// All custom accelerators whose device globs currently match something
    /// under /dev. One `Accelerator` per matching `[[probe]]` entry.
    fn accels(&self) -> Vec<Accelerator> {
        let home = match std::env::var_os("HOME") {
            Some(h) => h,
            None => return vec![],
        };
        let path = std::path::Path::new(&home).join(".config/accelrun/probes.toml");
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(_) => return vec![],
        };
        parse_probes(&text)
            .into_iter()
            .filter_map(|p| {
                let id = p.id.trim().to_string();
                let device_glob = p.device_glob.trim().to_string();
                // Skip blank/garbage entries (S1/S14): a 0-byte or nameless
                // probe must not outrank CPU in selection.
                if id.is_empty() || device_glob.is_empty() || p.mem_gib == 0 {
                    return None;
                }
                let nodes = glob_dev(&device_glob);
                if nodes.is_empty() {
                    return None;
                }
                Some(Accelerator {
                    backend: Backend::Custom,
                    name: id,
                    mem_total: p.mem_gib * 1024 * 1024 * 1024,
                    mem_bandwidth_gbps: 500.0,
                    devices: nodes,
                    unified_with_host: p.unified,
                })
            })
            .collect()
    }
}

impl Probe for CustomProbes {
    fn detect(&self) -> Option<Accelerator> {
        self.accels().into_iter().next()
    }

    fn detect_all(&self) -> Vec<Accelerator> {
        self.accels()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_multiple_probe_entries() {
        let text = r#"
[[probe]]
id = "tenstorrent"
device_glob = "/dev/tenstorrent/*"
mem_gib = 16
unified = false

[[probe]]
id = "cxl-pool"
device_glob = "/dev/cxl/*"
mem_gib = 64
unified = true
"#;
        let ps = parse_probes(text);
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].id, "tenstorrent");
        assert_eq!(ps[0].mem_gib, 16);
        assert!(!ps[0].unified);
        assert_eq!(ps[1].id, "cxl-pool");
        assert_eq!(ps[1].mem_gib, 64);
        assert!(ps[1].unified);
    }

    #[test]
    fn parse_inline_comments() {
        let text = r#"
[[probe]]
id = "inline" # note
device_glob = "/dev/nvidia[0-9]*"   # trailing comment
mem_gib = 16 # note
unified = true # note
"#;
        let ps = parse_probes(text);
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].id, "inline");
        assert_eq!(ps[0].device_glob, "/dev/nvidia[0-9]*");
        assert_eq!(ps[0].mem_gib, 16);
        assert!(ps[0].unified);
    }
}
