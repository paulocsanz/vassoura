use std::fs;
use std::path::{Path, PathBuf};

/// Regenerable directory names by default (config may override).
/// Deliberately conservative: `vendor` and `out` stay out (they may contain
/// local patches / data); add them in the config if you want them.
pub const DEFAULT_ARTIFACT_NAMES: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".turbo",
    ".output",
    ".parcel-cache",
    ".venv",
    "venv",
    "virtualenv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".gradle",
    ".terraform",
    "Pods",
    ".dart_tool",
    ".stack-work",
    ".lake",
    "cmake-build-debug",
    "cmake-build-release",
];

/// Directories never walked during the scan (they are data, never junk).
pub const PRUNE_DIRS: &[&str] = &[
    ".git",
    ".fonte",
    ".tools",
    ".claude",
    ".pr-worktrees",
    ".cursor-worktrees",
    "miniforge",
    "miniforge3",
    "miniconda",
    "miniconda3",
    "anaconda3",
];

/// Bound and cadence of the daemon eviction cycle.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct DaemonCfg {
    /// Maximum bytes removed per cycle (bound).
    #[serde(default = "default_max_bytes_per_cycle_gib")]
    pub max_bytes_per_cycle_gib: f64,
    /// Maximum items removed per cycle (bound).
    #[serde(default = "default_max_items_per_cycle")]
    pub max_items_per_cycle: usize,
    /// Minimum interval (seconds) between two eviction cycles (rate-limit).
    #[serde(default = "default_rate_limit_secs")]
    pub rate_limit_secs: u64,
    /// macOS notifications via osascript (best-effort, daemon only).
    #[serde(default = "default_notify")]
    pub notify: bool,
}

fn default_max_bytes_per_cycle_gib() -> f64 {
    // A cycle that fires has to be able to cross the low mark again.
    // 20 GiB was not enough: the scan takes ~1 h and the disk drops tens of
    // GiB in that time — the next cycle was born already underwater. 80 GiB
    // covers the typical distance between "critical" and the target of 100.
    80.0
}
fn default_max_items_per_cycle() -> usize {
    // The oldest are not always the largest; 30 small items do not
    // recover the disk. 200 is still a ceiling (it does not empty the working set).
    200
}
fn default_rate_limit_secs() -> u64 {
    // One destructive cycle per minute turned a stuck disk into a
    // delete/recreate machine gun (incident 2026-09). 5 min is still
    // responsive and lets regeneration show up as churn, not progress.
    300
}
fn default_notify() -> bool {
    true
}

impl Default for DaemonCfg {
    fn default() -> Self {
        Self {
            max_bytes_per_cycle_gib: default_max_bytes_per_cycle_gib(),
            max_items_per_cycle: default_max_items_per_cycle(),
            rate_limit_secs: default_rate_limit_secs(),
            notify: default_notify(),
        }
    }
}

/// Toggles for the tool classes (P1.3). A tool missing from PATH is
/// always fail-closed: the class is skipped and reported.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ToolsCfg {
    #[serde(default = "default_true")]
    pub ollama: bool,
    #[serde(default = "default_true")]
    pub docker: bool,
    #[serde(default = "default_true")]
    pub rustup: bool,
    /// How many of the newest versioned toolchains to keep.
    #[serde(default = "default_rustup_keep")]
    pub rustup_keep: usize,
    #[serde(default = "default_true")]
    pub elan: bool,
    /// How many of the newest versioned Lean (elan) toolchains to keep.
    #[serde(default = "default_elan_keep")]
    pub elan_keep: usize,
    #[serde(default = "default_true")]
    pub pnpm: bool,
    #[serde(default = "default_true")]
    pub go: bool,
}

fn default_true() -> bool {
    true
}
fn default_rustup_keep() -> usize {
    3
}
fn default_elan_keep() -> usize {
    2
}

impl Default for ToolsCfg {
    fn default() -> Self {
        Self {
            ollama: true,
            docker: true,
            rustup: true,
            rustup_keep: default_rustup_keep(),
            elan: true,
            elan_keep: default_elan_keep(),
            pnpm: true,
            go: true,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Config {
    pub version: u32,
    /// Append-only ledger of every eviction.
    pub ledger: PathBuf,
    /// Per-candidate "last seen" record (read-based LRU, P2.1).
    #[serde(default = "default_seen_db")]
    pub seen_db: PathBuf,
    /// Status directory (one file per metric, P2.2).
    #[serde(default = "default_status_dir")]
    pub status_dir: PathBuf,
    /// Free-space target (high watermark): cleanup evicts until here.
    pub until_free_gib: f64,
    /// Low watermark: below it the disk is "filling up" (daemon trigger, P1).
    pub low_watermark_gib: f64,
    /// Daemon loop interval (P1).
    pub watch_interval_secs: u64,
    /// Daemon bound and cadence (P1.1).
    #[serde(default)]
    pub daemon: DaemonCfg,
    /// Tool classes (P1.3).
    #[serde(default)]
    pub tools: ToolsCfg,
    /// Minimum age (days) before a build artifact is evictable.
    pub min_age_days_artifacts: u64,
    /// Minimum age (days) for an app cache (~/Library/Caches etc.).
    pub min_age_days_app_caches: u64,
    /// Minimum age (days) for a git worktree checkout (see `worktree_repos`).
    #[serde(default = "default_min_age_days_worktrees")]
    pub min_age_days_worktrees: u64,
    /// Minimum age (days) when disk is tight (< low_watermark). Fractional
    /// days allowed (0.125 = 3h). Never effective below `MIN_AGE_FLOOR_DAYS`.
    #[serde(default = "default_min_age_days_tight")]
    pub min_age_days_tight: f64,
    /// Roots where build artifacts are hunted (allowlist — nothing outside is touched).
    pub artifact_roots: Vec<PathBuf>,
    /// Roots whose children are app caches (allowlist).
    pub app_cache_roots: Vec<PathBuf>,
    /// Repos whose git worktrees are collectible (allowlist — empty means
    /// no worktree is ever touched). A worktree is only evicted clean,
    /// merged into its origin default branch, and older than
    /// `min_age_days_worktrees`; removal goes through `git worktree remove`.
    #[serde(default)]
    pub worktree_repos: Vec<PathBuf>,
    /// Per-root minimum age in days (longest matching prefix wins). Temp
    /// zones regenerate by the GB per hour — a 14-day cache age lets them
    /// eat the disk before the daemon acts (2026-10-03: /private/tmp went
    /// 1 → 73 GB in an afternoon). Overrides also shorten the churn guard
    /// for those roots: temp regenerating is harmless by definition.
    #[serde(default)]
    pub age_overrides: std::collections::HashMap<String, u64>,
    /// Directory names treated as artifacts.
    pub artifact_names: Vec<String>,
}

fn default_min_age_days_tight() -> f64 {
    // 3h: low enough to react to a critical disk within hours, high enough
    // that an in-flight build is never harvested (see MIN_AGE_FLOOR_DAYS).
    0.125
}

fn default_min_age_days_worktrees() -> u64 {
    // A worktree checkout holds source, not just build output: two weeks of
    // silence before touching it.
    14
}

/// Absolute floor for ANY minimum age in normal operation — tight mode and `--older-than`
/// included. Nothing younger than 1 hour is ever evicted automatically in normal mode.
/// Incident 2026-09: `min_age_days_tight = 0` let the daemon delete
/// minutes-old `dist/`/`node_modules` while the builds that wrote them were
/// still running; the agents rebuilt, the daemon re-deleted, and the FSEvents
/// storm took fseventsd to 84 GiB RSS.
pub const MIN_AGE_FLOOR_DAYS: f64 = 1.0 / 24.0;

/// Emergency minimum age floor (10 minutes) for regenerable build artifacts (`Class::Artifact`).
/// In extreme disk pressure (>= 95% full or < 15 GiB free), completed builds older than
/// 10 minutes (with no open files and unchanged mtime) become evictable to prevent the
/// machine from hitting ENOSPC and locking up. Worktrees and in-flight builds remain protected.
pub const EMERGENCY_MIN_AGE_FLOOR_DAYS: f64 = 10.0 / 1440.0;

/// Free-space floor in GiB below which the machine is in an emergency state regardless of disk size.
pub const EMERGENCY_FREE_GIB_FLOOR: f64 = 15.0;

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into()))
}

fn default_seen_db() -> PathBuf {
    home().join(".vassoura").join("seen.db")
}

fn default_status_dir() -> PathBuf {
    home().join("Vassoura")
}

pub fn expand(p: &Path) -> PathBuf {
    if let Some(s) = p.to_str() {
        if s == "~" {
            return home();
        }
        if let Some(rest) = s.strip_prefix("~/") {
            return home().join(rest);
        }
    }
    p.to_path_buf()
}

fn software_root() -> PathBuf {
    let sw = home().join("software");
    if sw.is_dir() {
        sw
    } else {
        home()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            ledger: home().join(".vassoura").join("ledger.jsonl"),
            seen_db: default_seen_db(),
            status_dir: default_status_dir(),
            until_free_gib: 100.0,
            low_watermark_gib: 40.0,
            watch_interval_secs: 300,
            min_age_days_artifacts: 1,
            min_age_days_app_caches: 14,
            min_age_days_worktrees: default_min_age_days_worktrees(),
            min_age_days_tight: default_min_age_days_tight(),
            daemon: DaemonCfg::default(),
            tools: ToolsCfg::default(),
            artifact_roots: vec![software_root()],
            app_cache_roots: vec![home().join("Library").join("Caches"), home().join(".cache")],
            worktree_repos: Vec::new(),
            age_overrides: std::collections::HashMap::new(),
            artifact_names: DEFAULT_ARTIFACT_NAMES.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl Config {
    /// Effective tight-mode minimum age (never below the hard floor).
    pub fn tight_min_age(&self) -> f64 {
        self.min_age_days_tight.max(MIN_AGE_FLOOR_DAYS)
    }

    /// Minimum age in days for a candidate of `class`, with emergency awareness.
    /// In emergency mode (OS survival / disk critical), regenerable build artifacts
    /// drop to `EMERGENCY_MIN_AGE_FLOOR_DAYS` (10 minutes).
    /// Worktrees NEVER drop below `MIN_AGE_FLOOR_DAYS` (1 hour) / worktree default.
    pub fn min_age_days_for_emergency(
        &self,
        class: crate::walk::Class,
        override_min: Option<f64>,
        emergency: bool,
    ) -> f64 {
        let floor = if emergency && class == crate::walk::Class::Artifact {
            EMERGENCY_MIN_AGE_FLOOR_DAYS
        } else {
            MIN_AGE_FLOOR_DAYS
        };
        let min = match (emergency, class) {
            (true, crate::walk::Class::Worktree) => self.min_age_days_worktrees as f64,
            _ => override_min.unwrap_or(match class {
                crate::walk::Class::Artifact => self.min_age_days_artifacts as f64,
                crate::walk::Class::AppCache => self.min_age_days_app_caches as f64,
                crate::walk::Class::Worktree => self.min_age_days_worktrees as f64,
            }),
        };
        min.max(floor)
    }

    /// Minimum age in days for a candidate of `class`. `override_min` (tight
    /// mode / `--older-than`) replaces the class default but NOTHING goes
    /// below `MIN_AGE_FLOOR_DAYS` — the "nothing-in-use" invariant is not
    /// configurable away.
    pub fn min_age_days_for(&self, class: crate::walk::Class, override_min: Option<f64>) -> f64 {
        self.min_age_days_for_emergency(class, override_min, false)
    }

    /// Explicit per-root age override (longest matching expanded prefix), with emergency floor.
    pub fn age_override_for_emergency(&self, path: &Path, emergency: bool) -> Option<f64> {
        let floor = if emergency {
            EMERGENCY_MIN_AGE_FLOOR_DAYS
        } else {
            MIN_AGE_FLOOR_DAYS
        };
        let mut best: Option<(usize, f64)> = None;
        for (root, days) in &self.age_overrides {
            let root = expand(Path::new(root));
            if path.starts_with(&root) || crate::walk::path_matches_root(path, &root) {
                let len = root.as_os_str().len();
                if best.map(|(l, _)| len > l).unwrap_or(true) {
                    best = Some((len, *days as f64));
                }
            }
        }
        best.map(|(_, d)| d.max(floor))
    }

    /// Explicit per-root age override (longest matching expanded prefix).
    pub fn age_override_for(&self, path: &Path) -> Option<f64> {
        self.age_override_for_emergency(path, false)
    }
}

fn serialize_pretty(cfg: &Config) -> String {
    format!(
        "# vassoura — watermarked build-artifact collector\n\
         # Anything outside artifact_roots/app_cache_roots is untouchable by construction.\n\
         # Minimum age protects what is in use; every removal goes to the ledger.\n\n{}",
        toml::to_string_pretty(cfg).expect("config serializes")
    )
}

/// Load the config. An explicit `--config` that does not exist is an error;
/// a missing default path is created with the defaults.
pub fn load(path: Option<&Path>) -> Result<(Config, PathBuf), String> {
    let default_path = home().join(".vassoura").join("config.toml");
    let (path, explicit) = match path {
        Some(p) => (expand(p), true),
        None => (default_path, false),
    };
    if !path.exists() {
        if explicit {
            return Err(format!("config not found: {}", path.display()));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let cfg = Config::default();
        fs::write(&path, serialize_pretty(&cfg))
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        eprintln!("# config created at {} (defaults; edit the roots if you want)", path.display());
        return Ok((cfg, path));
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let cfg: Config =
        toml::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if cfg.version != 1 {
        return Err(format!("version {} is not supported (expected 1)", cfg.version));
    }
    Ok((cfg, path))
}

/// Expand config roots to lexically canonical absolute paths.
pub fn expanded_roots(cfg: &Config) -> Vec<(crate::walk::Class, PathBuf)> {
    let mut v: Vec<(crate::walk::Class, PathBuf)> = cfg
        .artifact_roots
        .iter()
        .map(|p| (crate::walk::Class::Artifact, expand(p)))
        .collect();
    v.extend(
        cfg.app_cache_roots
            .iter()
            .map(|p| (crate::walk::Class::AppCache, expand(p))),
    );
    v.extend(
        cfg.worktree_repos
            .iter()
            .map(|p| (crate::walk::Class::Worktree, expand(p))),
    );
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A v1 config written before P1/P2 (without the new fields) stays
    /// valid: the new ones get defaults.
    #[test]
    fn v1_config_without_new_fields_still_parses() {
        let raw = r#"
version = 1
ledger = "/tmp/l.jsonl"
until_free_gib = 100.0
low_watermark_gib = 40.0
watch_interval_secs = 300
min_age_days_artifacts = 14
min_age_days_app_caches = 30
artifact_roots = ["/tmp/software"]
app_cache_roots = ["/tmp/Caches"]
artifact_names = ["node_modules", "target"]
"#;
        let cfg: Config = toml::from_str(raw).expect("v1 config parses");
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.daemon, DaemonCfg::default());
        assert_eq!(cfg.tools, ToolsCfg::default());
        assert_eq!(cfg.seen_db, default_seen_db());
        assert_eq!(cfg.status_dir, default_status_dir());
    }

    #[test]
    fn new_fields_round_trip() {
        let cfg = Config::default();
        let s = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back.daemon, cfg.daemon);
        assert_eq!(back.tools, cfg.tools);
        assert_eq!(back.seen_db, cfg.seen_db);
    }

    /// PARTIAL [daemon]/[tools] tables (e.g. only `notify = false`) also parse:
    /// each field gets its own default.
    #[test]
    fn partial_daemon_and_tools_tables_parse() {
        let raw = r#"
version = 1
ledger = "/tmp/l.jsonl"
until_free_gib = 100.0
low_watermark_gib = 40.0
watch_interval_secs = 300
min_age_days_artifacts = 14
min_age_days_app_caches = 30
artifact_roots = ["/tmp/software"]
app_cache_roots = ["/tmp/Caches"]
artifact_names = ["node_modules"]

[daemon]
notify = false

[tools]
ollama = false
"#;
        let cfg: Config = toml::from_str(raw).expect("partial table parses");
        assert!(!cfg.daemon.notify);
        assert_eq!(cfg.daemon.max_items_per_cycle, 200);
        assert_eq!(cfg.daemon.max_bytes_per_cycle_gib, 80.0);
        assert_eq!(cfg.daemon.rate_limit_secs, 300);
        assert!(!cfg.tools.ollama);
        assert_eq!(cfg.tools.rustup_keep, 3);
    }

    /// The incident config (2026-09) had `min_age_days_tight = 0` as a TOML
    /// *integer*. It must keep parsing into the f64 field.
    #[test]
    fn integer_tight_min_age_parses_as_float() {
        let raw = r#"
version = 1
ledger = "/tmp/l.jsonl"
until_free_gib = 100.0
low_watermark_gib = 40.0
watch_interval_secs = 300
min_age_days_artifacts = 1
min_age_days_app_caches = 14
min_age_days_tight = 0
artifact_roots = ["/tmp/software"]
app_cache_roots = ["/tmp/Caches"]
artifact_names = ["node_modules"]
"#;
        let cfg: Config = toml::from_str(raw).expect("integer 0 parses into f64");
        assert_eq!(cfg.min_age_days_tight, 0.0);
    }

    /// No config value — not tight mode, not `--older-than` — buys the right
    /// to evict something younger than `MIN_AGE_FLOOR_DAYS`.
    #[test]
    fn min_age_floor_is_not_configurable_away() {
        let mut cfg = Config::default();
        assert_eq!(cfg.min_age_days_for(crate::walk::Class::Artifact, None), 1.0);
        assert_eq!(cfg.min_age_days_for(crate::walk::Class::Artifact, Some(0.0)), MIN_AGE_FLOOR_DAYS);
        assert_eq!(cfg.min_age_days_for(crate::walk::Class::AppCache, Some(0.0)), MIN_AGE_FLOOR_DAYS);
        cfg.min_age_days_tight = 0.0;
        assert_eq!(cfg.tight_min_age(), MIN_AGE_FLOOR_DAYS);
        assert_eq!(MIN_AGE_FLOOR_DAYS, 1.0 / 24.0, "floor is one hour");
    }

    #[test]
    fn emergency_min_age_floor_protects_worktrees_and_drops_artifacts() {
        let cfg = Config::default();
        // In normal mode: floor is MIN_AGE_FLOOR_DAYS (1h)
        assert_eq!(cfg.min_age_days_for_emergency(crate::walk::Class::Artifact, Some(0.0), false), MIN_AGE_FLOOR_DAYS);
        assert_eq!(cfg.min_age_days_for_emergency(crate::walk::Class::Worktree, Some(0.0), false), MIN_AGE_FLOOR_DAYS);

        // In emergency mode:
        // Artifact drops to EMERGENCY_MIN_AGE_FLOOR_DAYS (10m)
        assert_eq!(cfg.min_age_days_for_emergency(crate::walk::Class::Artifact, Some(0.0), true), EMERGENCY_MIN_AGE_FLOOR_DAYS);
        // Worktree NEVER drops below MIN_AGE_FLOOR_DAYS / worktree default
        assert!(cfg.min_age_days_for_emergency(crate::walk::Class::Worktree, Some(0.0), true) >= MIN_AGE_FLOOR_DAYS);
    }
}
