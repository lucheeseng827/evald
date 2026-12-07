//! Which metrics the store takes: an allowlist of name patterns (`METRICS_STORE_DECISION.md`
//! §6.1–6.2). A metric whose name matches none is refused at the door and counted, never
//! stored: the store holds LLM-serving metrics, not whatever a Collector forwards.

/// The patterns every store starts with:
/// - `vllm:*`, `tgi_*` and `llamacpp:*` are the inference servers' own names, which a
///   Collector's `prometheus` receiver passes through unchanged;
/// - `DCGM_FI_*` is NVIDIA's GPU exporter, including its `DCGM_FI_PROF_*` profiling fields;
/// - `gen_ai.*` is the GenAI semantic conventions, which application SDKs emit. They have no
///   release to pin, so the prefix is taken as it stands.
pub const DEFAULT_PATTERNS: [&str; 5] = ["vllm:*", "tgi_*", "llamacpp:*", "DCGM_FI_*", "gen_ai.*"];

/// A set of name patterns. `*` matches any run of characters (none included); every other
/// character matches itself, case included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allowlist {
    patterns: Vec<String>,
}

impl Default for Allowlist {
    fn default() -> Self {
        Allowlist::new(std::iter::empty::<&str>())
    }
}

impl Allowlist {
    /// The default patterns plus `extra` (`--metrics-allow`). Empty entries are skipped.
    pub fn new<I, S>(extra: I) -> Allowlist
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut patterns: Vec<String> = DEFAULT_PATTERNS.iter().map(|p| p.to_string()).collect();
        for p in extra {
            let p = p.as_ref().trim();
            if !p.is_empty() && !patterns.iter().any(|q| q == p) {
                patterns.push(p.to_string());
            }
        }
        Allowlist { patterns }
    }

    /// The patterns, defaults first.
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }

    /// Whether `name` matches any pattern.
    pub fn allows(&self, name: &str) -> bool {
        self.patterns
            .iter()
            .any(|p| glob(p.as_bytes(), name.as_bytes()))
    }
}

/// `*`-only glob, iterative with one backtrack point: linear in practice, and no recursion a
/// crafted pattern could drive deep.
fn glob(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, n));
            p += 1;
        } else if p < pattern.len() && pattern[p] == name[n] {
            p += 1;
            n += 1;
        } else if let Some((sp, sn)) = star {
            p = sp + 1;
            n = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_take_the_servers_and_the_gpu_exporter_and_nothing_else() {
        let a = Allowlist::default();
        for name in [
            "vllm:num_requests_running",
            "vllm:prompt_tokens_total",
            "tgi_batch_next_size",
            "llamacpp:prompt_tokens_total",
            "DCGM_FI_DEV_GPU_UTIL_RATIO",
            "DCGM_FI_PROF_TENSOR_UTIL_RATIO",
            "gen_ai.client.operation.duration",
        ] {
            assert!(a.allows(name), "{name}");
        }
        for name in [
            "process_resident_memory_bytes",
            "python_gc_objects_collected_total",
            "http_request_duration_highr_seconds",
            "up",
            "scrape_duration_seconds",
            "dcgm_fi_dev_gpu_util",
            "vllm_num_requests_running",
        ] {
            assert!(!a.allows(name), "{name}");
        }
    }

    #[test]
    fn extra_patterns_add_to_the_defaults() {
        let a = Allowlist::new(["up", "node_*_bytes", " ", "vllm:*"]);
        assert_eq!(a.patterns().len(), DEFAULT_PATTERNS.len() + 2);
        assert!(a.allows("up"));
        assert!(!a.allows("upx"));
        assert!(a.allows("node_memory_MemFree_bytes"));
        assert!(!a.allows("node_memory_MemFree_bytes_total"));
        assert!(Allowlist::new(["*"]).allows("anything at all"));
    }

    #[test]
    fn the_glob_matches_stars_anywhere() {
        assert!(glob(b"a*b*c", b"aXXbYYc"));
        assert!(glob(b"a*b*c", b"abc"));
        assert!(!glob(b"a*b*c", b"aXXbYY"));
        assert!(glob(b"*", b""));
        assert!(!glob(b"", b"x"));
        assert!(glob(b"**x", b"x"));
        assert!(glob(b"a*a*a", b"aaaaa"));
        assert!(!glob(b"a*a*a", b"aa"));
    }
}
