use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::{expand, Config, PRUNE_DIRS};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Artifact,
    AppCache,
    /// A git worktree checkout (source tree). Its `.git` is a pointer file,
    /// not a repository — removal goes through `git worktree remove`, which
    /// refuses dirty or locked checkouts, and only after the merged gate.
    Worktree,
}

impl Class {
    pub fn label(self) -> &'static str {
        match self {
            Class::Artifact => "artifact",
            Class::AppCache => "app-cache",
            Class::Worktree => "worktree",
        }
    }
}

/// A cataloged regenerable directory: how much it occupies, when it was last
/// written (newest mtime found in the tree), and whether it contains `.git`
/// (contains → protected, never evicted).
#[derive(Debug, Clone)]
pub struct Candidate {
    pub path: PathBuf,
    pub class: Class,
    pub bytes: u64,
    /// Newest mtime of any entry in the tree (age / LRU fallback).
    pub newest_mtime: SystemTime,
    /// Mtime of the candidate root at scan time. This is what `clean`
    /// re-stats: comparing with `newest_mtime` marks "changed" on almost every
    /// directory, because an inner file is newer than the root.
    pub root_mtime: SystemTime,
    pub contains_git: bool,
    pub entries: u64,
}

pub struct Progress {
    entries: u64,
    bytes: u64,
    quiet: bool,
}

impl Progress {
    pub fn new(quiet: bool) -> Self {
        Self { entries: 0, bytes: 0, quiet }
    }
    fn tick(&mut self, add: u64) {
        self.entries += 1;
        self.bytes += add;
        if !self.quiet && self.entries.is_multiple_of(200_000) {
            eprint!("\r  … {} entries, {}", self.entries, crate::fmt_util::human(self.bytes));
            use std::io::Write;
            let _ = std::io::stderr().flush();
        }
    }
    pub fn finish(&self) {
        if !self.quiet && self.entries >= 200_000 {
            eprintln!();
        }
    }
}

/// Scan the config roots and return deduplicated candidates.
/// `root_filter` restricts the scan to a subdirectory (roots are
/// trimmed so we do not walk the world for nothing).
///
/// The installed `vassoura` binary scans in several worker processes
/// ([`crate::scan_pool`]). Tests and any other host stay in-process.
pub fn scan(cfg: &Config, root_filter: Option<&Path>, quiet: bool) -> Vec<Candidate> {
    scan_with(cfg, root_filter, quiet, None)
}

/// `deadline`: when the disk is already critical, stop after this long and
/// evict from whatever was measured. `None` waits for every job (a wedged
/// worker is still killed). In-process scans ignore the deadline and return
/// the full catalog, so LRU stays exact.
pub fn scan_with(
    cfg: &Config,
    root_filter: Option<&Path>,
    quiet: bool,
    deadline: Option<std::time::Duration>,
) -> Vec<Candidate> {
    scan_with_health(cfg, root_filter, quiet, deadline).0
}

/// Scan with the pool's health report — the daemon's scan-health breaker
/// reads worker deaths from here. When the pool cannot run at all the
/// in-process fallback is used AND flagged: under IO collapse that fallback
/// is what wedged processes in the kernel for hours.
pub fn scan_with_health(
    cfg: &Config,
    root_filter: Option<&Path>,
    quiet: bool,
    deadline: Option<std::time::Duration>,
) -> (Vec<Candidate>, crate::scan_pool::ScanHealth) {
    let (v, health, _) = scan_with_health_inner(cfg, root_filter, quiet, deadline, false, false);
    (v, health)
}

/// Parallel scan that enumerates `list_jobs` once, optionally reusing those jobs for
/// shallow missing-candidate probing on emergency or deadline-truncated cycles.
/// Returns `(candidates, health, workers_yielded_none_before_probe)`.
pub fn scan_with_health_and_probe(
    cfg: &Config,
    root_filter: Option<&Path>,
    quiet: bool,
    deadline: Option<std::time::Duration>,
    probe_missing: bool,
) -> (Vec<Candidate>, crate::scan_pool::ScanHealth, bool) {
    scan_with_health_inner(cfg, root_filter, quiet, deadline, probe_missing, true)
}

fn scan_with_health_inner(
    cfg: &Config,
    root_filter: Option<&Path>,
    quiet: bool,
    deadline: Option<std::time::Duration>,
    always_probe: bool,
    probe_on_truncated: bool,
) -> (Vec<Candidate>, crate::scan_pool::ScanHealth, bool) {
    if let Some(exe) = vassoura_exe() {
        let jobs = list_jobs(cfg, root_filter);
        match crate::scan_pool::run_with_jobs(&exe, cfg, jobs.clone(), deadline) {
            Ok((mut v, health)) => {
                let workers_empty = v.is_empty();
                let truncated = health.jobs_uncompleted > 0 || health.deadline_stopped > 0;
                if always_probe || (probe_on_truncated && truncated) {
                    let already: HashSet<PathBuf> = v.iter().map(|c| c.path.clone()).collect();
                    v.extend(scan_probe_missing_jobs(cfg, &jobs, &already));
                }
                return (v, health, workers_empty);
            }
            Err(e) => eprintln!("# warning: parallel scan unavailable ({e}); scanning in-process"),
        }
    }
    let v = scan_inprocess(cfg, root_filter, quiet);
    let empty = v.is_empty();
    (
        v,
        crate::scan_pool::ScanHealth { in_process_fallback: true, ..Default::default() },
        empty,
    )
}

/// Probe budget: a shallow measurement is a lower bound on size, good
/// enough to rank the biggest targets — the 80/20 with ~1% of the IO of a
/// full walk. 4_000 entries / 250ms per candidate (combined with `deps`/`.pnpm`
/// queue priority in `measure_inner` so `.fingerprint` dirs never starve `deps`).
pub(crate) fn measure_probe(path: &Path, class: Class) -> Candidate {
    let mut prog = Progress::new(true);
    let mut c = measure_inner(
        path,
        class,
        &mut prog,
        4_000,
        std::time::Duration::from_millis(250),
        &mut |_| {},
    );
    if class == Class::Worktree {
        c.contains_git = false;
    }
    c
}

/// Shallow scan for degraded mode (scan-health breaker): measures only the
/// immediate artifact/cache/worktree children of the allowlisted roots —
/// `list_jobs` already knows that shape, so this runs its jobs with probe
/// budgets instead of full hunts. Seconds where the full scan dies.
pub fn scan_probe(cfg: &Config, root_filter: Option<&Path>) -> Vec<Candidate> {
    scan_probe_missing(cfg, root_filter, &HashSet::new())
}

/// Probe only candidates not already present in `already_measured`.
pub fn scan_probe_missing(
    cfg: &Config,
    root_filter: Option<&Path>,
    already_measured: &HashSet<PathBuf>,
) -> Vec<Candidate> {
    let jobs = list_jobs(cfg, root_filter);
    scan_probe_missing_jobs(cfg, &jobs, already_measured)
}

pub(crate) fn scan_probe_missing_jobs(
    cfg: &Config,
    jobs: &[ScanJob],
    already_measured: &HashSet<PathBuf>,
) -> Vec<Candidate> {
    let names: HashSet<&str> = cfg.artifact_names.iter().map(|s| s.as_str()).collect();
    let mut out: Vec<Candidate> = Vec::new();
    for job in jobs {
        match job {
            ScanJob::Measure { path, class } => {
                if !already_measured.contains(path) {
                    out.push(measure_probe(path, *class));
                }
            }
            ScanJob::Hunt(dir) => {
                // one level only: regenerable-named children, nothing deeper
                let Ok(rd) = fs::read_dir(dir) else { continue };
                for entry in rd.flatten() {
                    let Ok(ft) = entry.file_type() else { continue };
                    if !ft.is_dir() || ft.is_symlink() {
                        continue;
                    }
                    let p = entry.path();
                    if is_artifact_candidate_dir_fast(&p, &names, false) && !already_measured.contains(&p) {
                        out.push(measure_probe(&p, Class::Artifact));
                    }
                }
            }
        }
    }
    accept(cfg, out)
}

fn vassoura_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if exe.file_name().is_some_and(|n| n == "vassoura") {
        Some(exe)
    } else {
        None
    }
}

fn scan_inprocess(cfg: &Config, root_filter: Option<&Path>, quiet: bool) -> Vec<Candidate> {
    let names: HashSet<&str> = cfg.artifact_names.iter().map(|s| s.as_str()).collect();
    let prune: HashSet<&str> = PRUNE_DIRS.iter().copied().collect();
    let mut out: Vec<Candidate> = Vec::new();
    let mut prog = Progress::new(quiet);

    for root in &cfg.artifact_roots {
        let root = expand(root);
        if !root.is_dir() {
            continue;
        }
        let scan_from = match root_filter.map(expand) {
            Some(f) if path_matches_root(&root, &f) => root.clone(),
            Some(f) if path_matches_root(&f, &root) => f,
            Some(_) => continue,
            None => root.clone(),
        };
        hunt(&scan_from, &names, &prune, &mut out, &mut prog);
    }

    for root in &cfg.app_cache_roots {
        let root = expand(root);
        if !root.is_dir() {
            continue;
        }
        let scan_from = match root_filter.map(expand) {
            Some(f) if path_matches_root(&root, &f) => root.clone(),
            Some(f) if path_matches_root(&f, &root) => f,
            Some(_) => continue,
            None => root.clone(),
        };
        for (path, class) in enumerate_app_cache_candidates(&root, &scan_from, &names) {
            out.push(measure(&path, class, &mut prog));
        }
    }

    for root in &cfg.worktree_repos {
        let repo = expand(root);
        if !repo.is_dir() {
            continue;
        }
        let in_scope = |wt: &Path| match root_filter.map(expand) {
            Some(f) => path_matches_root(wt, &f) || path_matches_root(&f, wt),
            None => true,
        };
        let origin_ref = crate::worktrees::origin_default(&repo);
        if let Some(oref) = origin_ref {
            let mut candidate_wts = Vec::new();
            let now = SystemTime::now();
            let one_hour = std::time::Duration::from_secs(3600);
            for wt in crate::worktrees::enumerate(&repo) {
                if !in_scope(&wt.path) {
                    continue;
                }
                if let Ok(md) = fs::symlink_metadata(&wt.path) {
                    if let Ok(mtime) = md.modified() {
                        if now.duration_since(mtime).unwrap_or_default() < one_hour {
                            continue;
                        }
                    }
                }
                candidate_wts.push(wt);
            }
            let merged_heads = crate::worktrees::filter_merged_heads(
                &repo,
                candidate_wts.iter().map(|w| w.head.as_str()),
                &oref,
            ).unwrap_or_default();

            for wt in candidate_wts {
                if merged_heads.contains(&wt.head) {
                    out.push(crate::worktrees::measure_worktree(&wt.path, &mut prog));
                }
            }
        }
    }

    prog.finish();
    accept(cfg, out)
}

fn has_cargo_target_name_shape(file_name: &str) -> bool {
    file_name.ends_with("-target")
        || file_name.ends_with("_target")
        || file_name.starts_with("target-")
        || file_name.starts_with("target_")
        || file_name.contains("-target-")
        || file_name.contains("_target_")
        || file_name.starts_with("cargo-")
        || file_name.starts_with("cargo_")
}

pub(crate) fn is_artifact_candidate_dir(path: &Path, names: &HashSet<&str>) -> bool {
    is_artifact_candidate_dir_fast(path, names, true)
}

pub(crate) fn is_artifact_candidate_dir_fast(
    path: &Path,
    names: &HashSet<&str>,
    check_cachedir_tag: bool,
) -> bool {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if names.contains(file_name) {
        return true;
    }
    if file_name == ".lake"
        || (file_name.ends_with(".dSYM") && !file_name.ends_with(".dylib.dSYM"))
        || has_cargo_target_name_shape(file_name)
    {
        return true;
    }
    if (file_name.starts_with("build-")
        || file_name.ends_with("-build")
        || file_name.starts_with("build_")
        || file_name.ends_with("_build"))
        && (path.join("CMakeCache.txt").exists() || path.join("build.ninja").exists())
    {
        return true;
    }
    if check_cachedir_tag && path.join("CACHEDIR.TAG").exists() {
        return true;
    }
    false
}

/// When encountering a pruned worktree-container directory (`.claude`,
/// `.pr-worktrees`, `.cursor-worktrees`), return the individual worktree
/// checkout directories inside it so their internal build artifacts
/// (`node_modules`, `target`, `.next`, `.turbo`, `.lake`) are still hunted
/// and measured without ever walking non-worktree `.claude` metadata or
/// treating the worktree checkout itself as an artifact.
pub(crate) fn worktree_checkouts_in_pruned_dir(path: &Path, name: &str) -> Vec<PathBuf> {
    let container = match name {
        ".claude" => path.join("worktrees"),
        ".pr-worktrees" | ".cursor-worktrees" => path.to_path_buf(),
        _ => return Vec::new(),
    };
    let Ok(rd) = fs::read_dir(&container) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let wt = entry.path();
        if is_writable_dir(&wt) {
            out.push(wt);
        }
    }
    out
}

/// True when `path` is a Cargo `target` directory (by name or `.rustc_info.json`)
/// containing Cargo profile subdirectories.
pub fn is_cargo_target_dir(path: &Path) -> bool {
    let Ok(md) = fs::symlink_metadata(path) else {
        return false;
    };
    if !md.is_dir() || md.is_symlink() || !is_writable_dir(path) {
        return false;
    }
    let has_rustc_info = path.join(".rustc_info.json").exists();
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name_matches = name == "target" || has_cargo_target_name_shape(name) || has_rustc_info;
    if !name_matches {
        return false;
    }
    has_rustc_info || path.join("debug").is_dir() || path.join("release").is_dir()
}

pub fn is_cargo_target_candidate(cand: &Candidate) -> bool {
    cand.class == Class::Artifact && !cand.contains_git && is_cargo_target_dir(&cand.path)
}

fn push_cargo_profile_intermediates(
    profile_dir: &Path,
    prog: &mut Progress,
    out: &mut Vec<Candidate>,
) {
    for sub_name in ["deps", "incremental", "build", "examples"] {
        let sub = profile_dir.join(sub_name);
        let Ok(md) = fs::symlink_metadata(&sub) else {
            continue;
        };
        if md.is_dir() && !md.is_symlink() && is_writable_dir(&sub) {
            out.push(measure_budgeted(&sub, Class::Artifact, prog, &mut |_| {}));
        }
    }
}

/// Decompose a pinned or mixed-age Cargo `target/` directory into its pure
/// intermediate compilation subtrees (`<profile>/{deps, incremental, build}`
/// and cross-compilation `<triple>` directories), leaving top-level linked
/// binaries (`target/debug/<daemon>`, `target/release/<daemon>`) untouched.
pub fn salvage_cargo_target_subcandidates(
    cfg: &Config,
    target_dir: &Path,
    is_pinned: &dyn Fn(&Path) -> bool,
) -> Vec<Candidate> {
    if !is_cargo_target_dir(target_dir) {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(target_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut prog = Progress::new(true);
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let child = entry.path();
        if !is_writable_dir(&child) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        if PRUNE_DIRS.contains(&name.as_str()) || name.starts_with('.') {
            continue;
        }
        let is_profile = name == "debug"
            || name == "release"
            || (child.join("deps").is_dir() && child.join(".fingerprint").is_dir());
        if is_profile {
            push_cargo_profile_intermediates(&child, &mut prog, &mut out);
            continue;
        }
        // Cross-compilation target-triple directory (e.g. aarch64-unknown-linux-musl, wasm32-unknown-unknown)
        let has_nested_profile = child.join("debug").is_dir() || child.join("release").is_dir();
        if name.contains('-') && has_nested_profile {
            if !is_pinned(&child) {
                out.push(measure_budgeted(&child, Class::Artifact, &mut prog, &mut |_| {}));
            } else {
                for nested in ["debug", "release"] {
                    let np = child.join(nested);
                    if np.is_dir() {
                        push_cargo_profile_intermediates(&np, &mut prog, &mut out);
                    }
                }
            }
        }
    }
    accept(cfg, out)
}

/// Helper to identify if a path is part of a Darwin `var/folders` structure.
///
/// On macOS, `getconf DARWIN_USER_TEMP_DIR` and `DARWIN_USER_CACHE_DIR` point to:
/// `/var/folders/<bucket>/<user_hash>/[T,C,X,0]/...`
/// (or `/private/var/folders/<bucket>/<user_hash>/[T,C,X,0]/...`).
///
/// The buckets (e.g. `q_`, `zz`) and user hashes contain directories for multiple
/// users and system daemons. Evicting at the bucket or hash level is impossible
/// (root permissions) and catastrophic. Furthermore, macOS daemons write to `T` and `C`
/// continuously, so the bucket directory is always 0 seconds old and in use.
///
#[cfg(unix)]
pub(crate) fn is_writable_dir(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) {
        unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
    } else {
        false
    }
}

#[cfg(not(unix))]
pub(crate) fn is_writable_dir(_path: &Path) -> bool {
    true
}

/// The actual regenerable build dust and test artifacts (e.g. Playwright, cargo test,
/// browser caches) sit as individual directories inside `T`, `C`, `X`, and `0` (depth 4
/// from `var/folders`).
pub(crate) fn is_var_folders_root(root: &Path) -> bool {
    let s = root.to_string_lossy();
    let s = s.trim_end_matches('/');
    s == "/var/folders" || s == "/private/var/folders" || s.ends_with("/var/folders")
}

pub(crate) fn strip_private_prefix(p: &Path) -> Option<PathBuf> {
    if let Ok(rel) = p.strip_prefix("/private") {
        Some(Path::new("/").join(rel))
    } else {
        None
    }
}

pub(crate) fn path_matches_root(path: &Path, root: &Path) -> bool {
    if path.starts_with(root) {
        return true;
    }
    if let Some(norm_path) = strip_private_prefix(path) {
        if norm_path.starts_with(root) {
            return true;
        }
    }
    if let Some(norm_root) = strip_private_prefix(root) {
        if path.starts_with(&norm_root) {
            return true;
        }
    }
    false
}

/// Discovers nested leaf cache directories inside monolithic application temp/cache roots.
///
/// Certain applications (e.g. Chrome code sign clones, Claude Desktop scratchpads)
/// maintain a top-level directory whose mtime is perpetually refreshed by daemon or
/// background activity. Evicting at the parent level either fails because files are in use,
/// or starves cleanup because the root never crosses the minimum age threshold.
/// This helper expands them to their discrete leaf session/clone candidates.
pub(crate) fn expand_nested_cache_leaves(
    path: &Path,
    candidates: &mut Vec<(PathBuf, Class)>,
) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name == "com.google.Chrome.code_sign_clone" {
        if let Ok(sub_rd) = fs::read_dir(path) {
            for sub_entry in sub_rd.flatten() {
                if sub_entry.file_type().map(|t| t.is_dir() && !t.is_symlink()).unwrap_or(false) {
                    let leaf = sub_entry.path();
                    if is_writable_dir(&leaf) {
                        candidates.push((leaf, Class::AppCache));
                    }
                }
            }
        }
        return true;
    }
    if name.starts_with("claude-") {
        if let Ok(sub_rd) = fs::read_dir(path) {
            for sub_entry in sub_rd.flatten() {
                if sub_entry.file_type().map(|t| t.is_dir() && !t.is_symlink()).unwrap_or(false) {
                    let mut found_session = false;
                    let sub_path = sub_entry.path();
                    if let Ok(sess_rd) = fs::read_dir(&sub_path) {
                        for sess_entry in sess_rd.flatten() {
                            if sess_entry.file_type().map(|t| t.is_dir() && !t.is_symlink()).unwrap_or(false) {
                                let leaf = sess_entry.path();
                                if is_writable_dir(&leaf) {
                                    candidates.push((leaf, Class::AppCache));
                                }
                                found_session = true;
                            }
                        }
                    }
                    if !found_session && is_writable_dir(&sub_path) {
                        candidates.push((sub_path, Class::AppCache));
                    }
                }
            }
        }
        return true;
    }
    false
}

/// Enumerate candidate directories inside an `app_cache_roots` entry.
///
/// For standard cache roots (e.g. `~/Library/Caches`, `/private/tmp`), this
/// returns the immediate child directories.
/// For Darwin `var/folders` roots, this traverses down to depth 4 (the child
/// directories inside `T`, `C`, `X`, `0`) where discrete test and build artifacts
/// reside.
pub(crate) fn enumerate_app_cache_candidates(
    root: &Path,
    scan_from: &Path,
    names: &HashSet<&str>,
) -> Vec<(PathBuf, Class)> {
    let mut candidates = Vec::new();

    if is_var_folders_root(root) {
        let rel_depth = if let Ok(rel) = scan_from.strip_prefix(root) {
            rel.components().count()
        } else if let Some(norm_scan) = strip_private_prefix(scan_from) {
            if let Ok(rel) = norm_scan.strip_prefix(root) {
                rel.components().count()
            } else {
                0
            }
        } else if let Some(norm_root) = strip_private_prefix(root) {
            if let Ok(rel) = scan_from.strip_prefix(&norm_root) {
                rel.components().count()
            } else {
                0
            }
        } else {
            0
        };

        if rel_depth >= 4 {
            if !is_writable_dir(scan_from) {
                return candidates;
            }
            if let Ok(meta) = fs::symlink_metadata(scan_from) {
                if meta.is_dir() && !meta.is_symlink() {
                    if expand_nested_cache_leaves(scan_from, &mut candidates) {
                        return candidates;
                    }
                    let class = if is_artifact_candidate_dir(scan_from, names) {
                        Class::Artifact
                    } else {
                        Class::AppCache
                    };
                    candidates.push((scan_from.to_path_buf(), class));
                }
            }
            return candidates;
        }

        let remaining_levels = 4 - rel_depth;
        let mut current_dirs = vec![scan_from.to_path_buf()];

        // Levels 0..2 (`/private/var/folders`, `<bucket>`, `<user_hash>`) include
        // `root:wheel 0755` parents that are readable/traversable but NOT writable by
        // the user; traverse via `read_dir` and enforce `is_writable_dir` only at depth 3+.
        for _ in 1..remaining_levels {
            let mut next_dirs = Vec::new();
            for dir in current_dirs {
                if let Ok(rd) = fs::read_dir(dir) {
                    for entry in rd.flatten() {
                        if entry.file_type().map(|t| t.is_dir() && !t.is_symlink()).unwrap_or(false) {
                            next_dirs.push(entry.path());
                        }
                    }
                }
            }
            current_dirs = next_dirs;
        }

        for dir in current_dirs {
            if !is_writable_dir(&dir) {
                continue;
            }
            if let Ok(rd) = fs::read_dir(dir) {
                for entry in rd.flatten() {
                    if entry.file_type().map(|t| t.is_dir() && !t.is_symlink()).unwrap_or(false) {
                        let path = entry.path();
                        if !is_writable_dir(&path) {
                            continue;
                        }
                        if expand_nested_cache_leaves(&path, &mut candidates) {
                            continue;
                        }
                        let class = if is_artifact_candidate_dir(&path, names) {
                            Class::Artifact
                        } else {
                            Class::AppCache
                        };
                        candidates.push((path, class));
                    }
                }
            }
        }
        return candidates;
    }

    if let Ok(rd) = fs::read_dir(scan_from) {
        for entry in rd.flatten() {
            if entry.file_type().map(|t| t.is_dir() && !t.is_symlink()).unwrap_or(false) {
                let path = entry.path();
                if !is_writable_dir(&path) {
                    continue;
                }
                if expand_nested_cache_leaves(&path, &mut candidates) {
                    continue;
                }
                let class = if is_artifact_candidate_dir(&path, names) {
                    Class::Artifact
                } else {
                    Class::AppCache
                };
                candidates.push((path, class));
            }
        }
    }

    candidates
}

/// Drop candidates outside the allowlist and duplicate paths.
pub(crate) fn accept(cfg: &Config, mut out: Vec<Candidate>) -> Vec<Candidate> {
    let allowed = crate::config::expanded_roots(cfg);
    let mut seen: HashSet<PathBuf> = HashSet::new();
    out.retain(|c| {
        let ok = allowed.iter().any(|(class, root)| {
            let class_match = c.class == Class::Worktree
                || *class == c.class
                || (*class == Class::AppCache && c.class == Class::Artifact);
            class_match && path_matches_root(&c.path, root)
        }) && seen.insert(c.path.clone());
        ok
    });
    out
}

/// One unit of parallel work: a project tree to hunt, or a single
/// cache/artifact directory to measure.
#[derive(Clone)]
pub(crate) enum ScanJob {
    Hunt(PathBuf),
    Measure { path: PathBuf, class: Class },
}

struct ShallowBudget {
    visited_total: usize,
    max_total: usize,
    deadline: std::time::Instant,
}

impl ShallowBudget {
    fn new() -> Self {
        Self {
            visited_total: 0,
            max_total: 4_000,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(2),
        }
    }

    fn exhausted(&self) -> bool {
        self.visited_total >= self.max_total || std::time::Instant::now() >= self.deadline
    }
}

/// Top-level jobs. A wedge inside one job must not be the whole scan,
/// so each immediate child of an allowlisted root is its own job.
pub(crate) fn list_jobs(cfg: &Config, root_filter: Option<&Path>) -> Vec<ScanJob> {
    let names: HashSet<&str> = cfg.artifact_names.iter().map(|s| s.as_str()).collect();
    let prune: HashSet<&str> = PRUNE_DIRS.iter().copied().collect();
    let mut artifact_measure_jobs = Vec::new();
    let mut cache_measure_jobs = Vec::new();
    let mut worktree_measure_jobs = Vec::new();
    let mut hunt_jobs = Vec::new();

    let mut budget = ShallowBudget::new();
    for root in &cfg.artifact_roots {
        let root = expand(root);
        if !root.is_dir() {
            continue;
        }
        let scan_from = match root_filter.map(expand) {
            Some(f) if path_matches_root(&root, &f) => root.clone(),
            Some(f) if path_matches_root(&f, &root) => f,
            Some(_) => continue,
            None => root.clone(),
        };
        for job in split_root(&scan_from, &names, &prune, 0, &mut budget) {
            match job {
                ScanJob::Measure { .. } => artifact_measure_jobs.push(job),
                ScanJob::Hunt(..) => hunt_jobs.push(job),
            }
        }
    }
    for root in &cfg.app_cache_roots {
        let root = expand(root);
        if !root.is_dir() {
            continue;
        }
        let scan_from = match root_filter.map(expand) {
            Some(f) if path_matches_root(&root, &f) => root.clone(),
            Some(f) if path_matches_root(&f, &root) => f,
            Some(_) => continue,
            None => root.clone(),
        };
        for (path, class) in enumerate_app_cache_candidates(&root, &scan_from, &names) {
            match class {
                Class::Artifact => artifact_measure_jobs.push(ScanJob::Measure { path, class }),
                _ => cache_measure_jobs.push(ScanJob::Measure { path, class }),
            }
        }
    }
    for repo in &cfg.worktree_repos {
        let repo = expand(repo);
        if !repo.is_dir() {
            continue;
        }
        let in_scope = |wt: &Path| match root_filter.map(expand) {
            Some(f) => path_matches_root(wt, &f) || path_matches_root(&f, wt),
            None => true,
        };
        let origin_ref = crate::worktrees::origin_default(&repo);
        if let Some(oref) = origin_ref {
            let mut candidate_wts = Vec::new();
            let now = SystemTime::now();
            let one_hour = std::time::Duration::from_secs(3600);
            for wt in crate::worktrees::enumerate(&repo) {
                if !in_scope(&wt.path) {
                    continue;
                }
                // Invariant 4: minimum age floor is 1h. If the root was modified
                // within the last hour, it is actively in use and cannot be evicted.
                if let Ok(md) = fs::symlink_metadata(&wt.path) {
                    if let Ok(mtime) = md.modified() {
                        if now.duration_since(mtime).unwrap_or_default() < one_hour {
                            continue;
                        }
                    }
                }
                candidate_wts.push(wt);
            }
            let merged_heads = crate::worktrees::filter_merged_heads(
                &repo,
                candidate_wts.iter().map(|w| w.head.as_str()),
                &oref,
            ).unwrap_or_default();

            for wt in candidate_wts {
                if merged_heads.contains(&wt.head) {
                    worktree_measure_jobs.push(ScanJob::Measure { path: wt.path, class: Class::Worktree });
                }
            }
        }
    }

    // Priority order under cycle deadlines:
    // 1. Artifact Measure jobs (`target`, `node_modules`, `/tmp/*-target`): multi-GiB yield, 10m emergency floor
    // 2. AppCache Measure jobs (`~/Library/Caches/*`, `/var/folders` leaves)
    // 3. Worktree Measure jobs (40k-entry source checkouts, 14-day min age)
    // 4. Deep recursive Hunt jobs (rotated each critical cycle)
    let mut jobs = artifact_measure_jobs;
    jobs.extend(cache_measure_jobs);
    jobs.extend(worktree_measure_jobs);
    jobs.extend(hunt_jobs);
    jobs
}

fn has_sub_projects_or_repos(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else { return false };
    for entry in rd.flatten() {
        if let Ok(ft) = entry.file_type() {
            if ft.is_dir() && !ft.is_symlink() {
                let p = entry.path();
                if p.join(".git").exists()
                    || p.join("Cargo.toml").exists()
                    || p.join("package.json").exists()
                    || p.join("pyproject.toml").exists()
                    || p.join("go.mod").exists()
                {
                    return true;
                }
            }
        }
    }
    false
}

fn split_root(
    dir: &Path,
    names: &HashSet<&str>,
    prune: &HashSet<&str>,
    container_depth: usize,
    budget: &mut ShallowBudget,
) -> Vec<ScanJob> {
    let mut jobs = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else { return jobs };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if prune.contains(name.as_ref()) {
            for wt in worktree_checkouts_in_pruned_dir(&path, name.as_ref()) {
                find_shallow_artifacts(&wt, 2, names, prune, &mut jobs, budget);
                jobs.push(ScanJob::Hunt(wt));
            }
            continue;
        }
        if is_artifact_candidate_dir(&path, names) {
            jobs.push(ScanJob::Measure { path, class: Class::Artifact });
        } else if container_depth < 2
            && !path.join(".git").exists()
            && has_sub_projects_or_repos(&path)
        {
            // Container directory without its own .git (e.g. software/railway, software/estrutura):
            // split its immediate children into jobs so parallel workers can balance
            // sub-projects across the pool instead of one worker doing 100 repos alone.
            let sub = split_root(&path, names, prune, container_depth + 1, budget);
            if sub.is_empty() {
                jobs.push(ScanJob::Hunt(path));
            } else {
                jobs.extend(sub);
            }
        } else {
            // Check for shallow artifacts in this repository/workspace directory
            // up to depth 5 (e.g. pedradb/target, forja/engine/target,
            // janela/sdk/rust/jurioteca_cli/target, determinismo/bugbounty/*/*/*.dSYM,
            // and .claude/worktrees/*/{node_modules,target,.turbo}) and promote them
            // to Measure jobs so they run ahead of deep recursive Hunt scans.
            find_shallow_artifacts(&path, 5, names, prune, &mut jobs, budget);
            jobs.push(ScanJob::Hunt(path));
        }
    }
    jobs
}

fn find_shallow_artifacts(
    dir: &Path,
    depth: usize,
    names: &HashSet<&str>,
    prune: &HashSet<&str>,
    jobs: &mut Vec<ScanJob>,
    budget: &mut ShallowBudget,
) {
    use std::collections::VecDeque;
    if depth == 0 {
        return;
    }
    let mut queue = VecDeque::new();
    queue.push_back((dir.to_path_buf(), depth));
    let mut per_root_visited = 0usize;

    while let Some((cur, rem_depth)) = queue.pop_front() {
        // Always allow direct top-level inspection of the repo root (`cur == dir`)
        // so shallow repo targets are promoted even if earlier container repos hit `budget`.
        if cur != dir && (per_root_visited >= 400 || budget.exhausted()) {
            break;
        }
        per_root_visited += 1;
        budget.visited_total += 1;
        let Ok(rd) = fs::read_dir(&cur) else { continue };
        let check_cachedir_tag = rem_depth >= 4;
        let mut subdirs_to_descend = Vec::new();
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_dir() || ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if prune.contains(name_str.as_ref()) {
                for wt in worktree_checkouts_in_pruned_dir(&path, name_str.as_ref()) {
                    let Ok(wt_rd) = fs::read_dir(&wt) else { continue };
                    for wt_entry in wt_rd.flatten() {
                        let Ok(wt_ft) = wt_entry.file_type() else { continue };
                        if !wt_ft.is_dir() || wt_ft.is_symlink() {
                            continue;
                        }
                        let wt_child = wt_entry.path();
                        if is_artifact_candidate_dir_fast(&wt_child, names, false) {
                            jobs.push(ScanJob::Measure {
                                path: wt_child,
                                class: Class::Artifact,
                            });
                        } else if !budget.exhausted() && per_root_visited < 400 {
                            queue.push_back((wt_child, 1));
                        }
                    }
                }
                continue;
            }
            if is_artifact_candidate_dir_fast(&path, names, check_cachedir_tag) {
                jobs.push(ScanJob::Measure {
                    path,
                    class: Class::Artifact,
                });
            } else if rem_depth > 1 {
                subdirs_to_descend.push(path);
            }
        }
        // Avoid descending into huge data buckets or source trees (> 64 non-artifact subdirs)
        if subdirs_to_descend.len() <= 64 {
            for sub in subdirs_to_descend {
                queue.push_back((sub, rem_depth - 1));
            }
        }
    }
}

/// Manual recursion: on a regenerable name, measure and do NOT descend
/// (node_modules inside node_modules belongs to the outer owner).
fn hunt(dir: &Path, names: &HashSet<&str>, prune: &HashSet<&str>, out: &mut Vec<Candidate>, prog: &mut Progress) {
    hunt_emit(dir, names, prune, prog, false, &mut |_| {}, &mut |c| out.push(c));
}

/// `budgeted`: worker processes cap each candidate and emit heartbeats so
/// the parent can kill a wedged `lstat` without losing the other jobs.
pub(crate) fn hunt_emit(
    dir: &Path,
    names: &HashSet<&str>,
    prune: &HashSet<&str>,
    prog: &mut Progress,
    budgeted: bool,
    beat: &mut dyn FnMut(Option<&Candidate>),
    on_cand: &mut dyn FnMut(Candidate),
) {
    beat(None);
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if prune.contains(name.as_ref()) {
            for wt in worktree_checkouts_in_pruned_dir(&path, name.as_ref()) {
                hunt_emit(&wt, names, prune, prog, budgeted, beat, on_cand);
            }
            continue;
        }
        if is_artifact_candidate_dir(&path, names) {
            let c = if budgeted {
                measure_budgeted(&path, Class::Artifact, prog, &mut |c| beat(Some(c)))
            } else {
                measure(&path, Class::Artifact, prog)
            };
            on_cand(c);
        } else {
            hunt_emit(&path, names, prune, prog, budgeted, beat, on_cand);
        }
    }
}

pub(crate) fn mtime_of(md: &std::fs::Metadata) -> Option<SystemTime> {
    md.modified().ok()
}

/// Worker-side measure. Caps the walk so one enormous tree returns a lower
/// bound instead of occupying a worker for the rest of the cycle. Heartbeats
/// (`beat`) are what the parent watches: a blocked `lstat` stops them, and
/// the parent kills that process.
pub(crate) fn measure_budgeted(
    path: &Path,
    class: Class,
    prog: &mut Progress,
    beat: &mut dyn FnMut(&Candidate),
) -> Candidate {
    // 40k entries is enough to know a tree is huge and, via BFS, to have seen
    // the shallow mtimes that decide age. 10s bounds a slow-but-alive disk.
    measure_inner(path, class, prog, 40_000, std::time::Duration::from_secs(10), beat)
}

/// Measure the tree: summed bytes (without following symlinks), newest mtime
/// of any entry (file or directory), and presence of `.git`.
fn measure(path: &Path, class: Class, prog: &mut Progress) -> Candidate {
    measure_inner(
        path,
        class,
        prog,
        u64::MAX,
        std::time::Duration::from_secs(86_400),
        &mut |_| {},
    )
}

/// Public entry for non-hunt sources (worktree enumeration) that need the
/// full, unbudgeted measurement.
pub(crate) fn measure_path(path: &Path, class: Class, prog: &mut Progress) -> Candidate {
    measure(path, class, prog)
}

fn measure_inner(
    path: &Path,
    class: Class,
    prog: &mut Progress,
    entry_cap: u64,
    budget: std::time::Duration,
    beat: &mut dyn FnMut(&Candidate),
) -> Candidate {
    use std::collections::VecDeque;
    use std::time::Instant;

    let mut bytes = 0u64;
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut root_mtime = SystemTime::UNIX_EPOCH;
    let mut contains_git = false;
    let mut entries = 0u64;
    let started = Instant::now();

    if let Ok(md) = fs::symlink_metadata(path) {
        if let Some(t) = mtime_of(&md) {
            newest = t;
            root_mtime = t;
        }
    }

    let make_cand = |bytes: u64, newest: SystemTime, entries: u64, contains_git: bool| Candidate {
        path: path.to_path_buf(),
        class,
        bytes,
        newest_mtime: newest,
        root_mtime,
        contains_git: if class == Class::Worktree { false } else { contains_git },
        entries,
    };

    beat(&make_cand(bytes, newest, entries, contains_git));

    // BFS: a fresh file near the top is seen before the cap cuts the walk.
    let mut queue = VecDeque::new();
    queue.push_back(path.to_path_buf());
    while let Some(dir) = queue.pop_front() {
        if entries >= entry_cap || started.elapsed() >= budget {
            break;
        }
        beat(&make_cand(bytes, newest, entries, contains_git));
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            if entries >= entry_cap || started.elapsed() >= budget {
                break;
            }
            beat(&make_cand(bytes, newest, entries, contains_git));
            let Ok(md) = fs::symlink_metadata(entry.path()) else { continue };
            let ft = md.file_type();
            prog.tick(if ft.is_dir() { 0 } else { md.len() });
            entries += 1;
            if let Some(t) = mtime_of(&md) {
                if t > newest {
                    newest = t;
                }
            }
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                let dname = entry.file_name();
                if dname == ".git" {
                    contains_git = true;
                    continue;
                }
                if matches!(dname.to_str(), Some("deps" | "debug" | "release" | ".pnpm")) {
                    queue.push_front(entry.path());
                } else {
                    queue.push_back(entry.path());
                }
                continue;
            }
            bytes += md.len();
        }
    }

    make_cand(bytes, newest, entries, contains_git)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn age_dir(p: &Path, days: u64) {
        let t = filetime::FileTime::from_system_time(
            SystemTime::now() - Duration::from_secs(days * 86400),
        );
        filetime::set_file_times(p, t, t).unwrap();
    }

    fn mk(p: &Path, bytes: usize, days: u64) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![b'x'; bytes]).unwrap();
        age_dir(p, days);
        age_dir(p.parent().unwrap(), days);
    }

    #[test]
    fn hunt_measures_skips_symlink_git_and_nested() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        mk(&root.join("a/node_modules/pkg.js"), 100, 40);
        mk(&root.join("b/target/lib.rlib"), 200, 10);
        // inside .git: untouchable
        mk(&root.join(".git/node_modules/x.js"), 999, 400);
        // symlink with a regenerable name: skipped
        std::os::unix::fs::symlink(root.join("a"), root.join("c")).unwrap();
        std::os::unix::fs::symlink(root.join("a/node_modules"), root.join("d")).unwrap();

        let names: HashSet<&str> = ["node_modules", "target"].into_iter().collect();
        let prune: HashSet<&str> = [".git"].into_iter().collect();
        let mut out = Vec::new();
        let mut prog = Progress::new(true);
        hunt(root, &names, &prune, &mut out, &mut prog);

        out.sort_by_key(|c| c.path.clone());
        assert_eq!(out.len(), 2, "symlink and .git do not count: {:?}", out);
        assert_eq!(out[0].path, root.join("a/node_modules"));
        assert_eq!(out[0].bytes, 100);
        assert_eq!(out[1].bytes, 200);
        assert!(out[0].newest_mtime < SystemTime::now() - Duration::from_secs(39 * 86400));
    }

    #[test]
    fn measure_detects_nested_git_and_fresh_file() {
        let tmp = tempfile::tempdir().unwrap();
        let nm = tmp.path().join("node_modules");
        mk(&nm.join("dep/index.js"), 10, 40);
        std::fs::create_dir_all(nm.join("dep/.git")).unwrap();
        age_dir(&nm.join("dep/.git"), 400);

        let mut prog = Progress::new(true);
        let c = measure(&nm, Class::Artifact, &mut prog);
        assert!(c.contains_git, "inner .git must be detected");
    }

    #[test]
    fn probe_scan_finds_shallow_artifacts_without_deep_walking() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // shallow: artifact dir directly under the root
        mk(&root.join("proj-a/target/lib.rlib"), 300, 40);
        // a container with an inner REPO is split into Measure jobs by
        // list_jobs — its node_modules is probed at the job level
        std::fs::create_dir_all(root.join("container/proj-b/.git")).unwrap();
        mk(&root.join("container/proj-b/node_modules/x.js"), 500, 40);
        // artifact dir under a plain project dir: probed as Hunt 1-level
        mk(&root.join("proj-c/target/inner/deep.rlib"), 700, 40);

        let cfg = Config {
            artifact_roots: vec![root.to_path_buf()],
            app_cache_roots: vec![],
            worktree_repos: vec![],
            artifact_names: vec!["target".into(), "node_modules".into()],
            ..Config::default()
        };
        let cands = scan_probe(&cfg, None);
        let mut paths: Vec<_> = cands.iter().map(|c| c.path.display().to_string()).collect();
        paths.sort();
        assert_eq!(paths.len(), 3, "{paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("proj-a/target")), "{paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("proj-b/node_modules")), "{paths:?}");
        assert!(paths.iter().any(|p| p.ends_with("proj-c/target")), "{paths:?}");
        assert!(cands.iter().all(|c| c.bytes > 0), "probe measures a lower bound: {:?}", cands);
    }

    #[test]
    fn app_cache_detects_target_directories_as_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_root = tmp.path();

        let target1 = cache_root.join("caixote-vigia-target");
        let target2 = cache_root.join("target-vigia");
        let target3 = cache_root.join("cargo-boundary");
        let target4 = cache_root.join("custom-build-tagged");
        let normal_cache = cache_root.join("com.apple.Safari");

        std::fs::create_dir_all(&target1).unwrap();
        std::fs::create_dir_all(&target2).unwrap();
        std::fs::create_dir_all(&target3).unwrap();
        std::fs::create_dir_all(&target4).unwrap();
        std::fs::write(target4.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
        std::fs::create_dir_all(&normal_cache).unwrap();

        let names: HashSet<&str> = ["target", "node_modules"].into_iter().collect();
        assert!(is_artifact_candidate_dir(&target1, &names));
        assert!(is_artifact_candidate_dir(&target2, &names));
        assert!(is_artifact_candidate_dir(&target3, &names));
        assert!(is_artifact_candidate_dir(&target4, &names));
        assert!(!is_artifact_candidate_dir(&normal_cache, &names));

        let cfg = Config {
            artifact_roots: vec![],
            app_cache_roots: vec![cache_root.to_path_buf()],
            worktree_repos: vec![],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        for job in jobs {
            match job {
                ScanJob::Measure { path, class } => {
                    if path == normal_cache {
                        assert_eq!(class, Class::AppCache);
                    } else {
                        assert_eq!(class, Class::Artifact, "path {} should be Artifact", path.display());
                    }
                }
                ScanJob::Hunt(p) => panic!("unexpected Hunt job for app_cache_roots: {}", p.display()),
            }
        }
    }

    #[test]
    fn list_jobs_prioritizes_measure_ahead_of_hunt() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let art_dir = root.join("software/proj");
        let cache_dir = root.join("cache/some-cache");
        std::fs::create_dir_all(&art_dir).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();

        let cfg = Config {
            artifact_roots: vec![root.join("software")],
            app_cache_roots: vec![root.join("cache")],
            worktree_repos: vec![],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        let mut seen_hunt = false;
        for job in jobs {
            match job {
                ScanJob::Measure { .. } => {
                    assert!(!seen_hunt, "Measure job must come before any Hunt job");
                }
                ScanJob::Hunt(..) => {
                    seen_hunt = true;
                }
            }
        }
    }

    #[test]
    fn darwin_var_folders_enumerates_leaf_candidates_not_bucket() {
        let tmp = tempfile::tempdir().unwrap();
        let var_folders = tmp.path().join("var/folders");
        let bucket = var_folders.join("q_");
        let user_hash = bucket.join("5tskc6890_z2pk73666wb_m40000gn");
        let temp_dir = user_hash.join("T");
        let cache_dir = user_hash.join("C");
        let cand1 = temp_dir.join("playwright-artifacts-dead");
        let cand2 = temp_dir.join("cargo-test-target");
        let cand3 = cache_dir.join("com.google.Chrome");

        std::fs::create_dir_all(&cand1).unwrap();
        std::fs::create_dir_all(&cand2).unwrap();
        std::fs::create_dir_all(&cand3).unwrap();
        std::fs::write(cand1.join("trace.zip"), b"trace").unwrap();
        std::fs::write(cand2.join("output"), b"build").unwrap();
        std::fs::write(cand3.join("data"), b"cache").unwrap();

        let cfg = Config {
            artifact_roots: vec![],
            app_cache_roots: vec![var_folders.clone()],
            worktree_repos: vec![],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        let mut job_map = std::collections::HashMap::new();
        for j in jobs {
            match j {
                ScanJob::Measure { path, class } => {
                    job_map.insert(path, class);
                }
                ScanJob::Hunt(p) => panic!("unexpected Hunt job: {}", p.display()),
            }
        }

        assert!(!job_map.contains_key(&bucket), "bucket directory q_ must not be candidate");
        assert!(!job_map.contains_key(&user_hash), "user hash directory must not be candidate");
        assert!(!job_map.contains_key(&temp_dir), "T directory must not be candidate");
        assert!(!job_map.contains_key(&cache_dir), "C directory must not be candidate");

        assert_eq!(job_map.get(&cand1), Some(&Class::AppCache));
        assert_eq!(job_map.get(&cand2), Some(&Class::Artifact));
        assert_eq!(job_map.get(&cand3), Some(&Class::AppCache));

        // Scan in-process also finds the leaf candidates and measures bytes
        let scanned = scan_inprocess(&cfg, None, true);
        assert_eq!(scanned.len(), 3);
        assert!(scanned.iter().all(|c| c.bytes > 0));

        // Root filter down to T only returns T items
        let filtered_jobs = list_jobs(&cfg, Some(&temp_dir));
        assert_eq!(filtered_jobs.len(), 2);
        let filtered_paths: Vec<_> = filtered_jobs.into_iter().map(|j| match j {
            ScanJob::Measure { path, .. } => path,
            ScanJob::Hunt(..) => unreachable!(),
        }).collect();
        assert!(filtered_paths.contains(&cand1));
        assert!(filtered_paths.contains(&cand2));
        assert!(!filtered_paths.contains(&cand3));
    }

    #[test]
    fn path_matches_root_handles_darwin_private_symlink_aliases() {
        assert!(path_matches_root(Path::new("/private/var/folders/q_/item"), Path::new("/var/folders")));
        assert!(path_matches_root(Path::new("/var/folders/q_/item"), Path::new("/private/var/folders")));
        assert!(path_matches_root(Path::new("/private/tmp/cargo-target"), Path::new("/tmp")));
        assert!(path_matches_root(Path::new("/tmp/cargo-target"), Path::new("/private/tmp")));
        assert!(path_matches_root(Path::new("/Users/paulo/software"), Path::new("/Users/paulo/software")));
        assert!(!path_matches_root(Path::new("/etc/passwd"), Path::new("/tmp")));
        assert!(!path_matches_root(Path::new("/var/folders"), Path::new("/tmp")));
    }

    #[test]
    fn darwin_var_folders_isolates_chrome_code_sign_clones() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("var/folders");
        let clone_dir = root.join("q_/hash_123/X/com.google.Chrome.code_sign_clone");
        let clone1 = clone_dir.join("code_sign_clone.ABCDEF");
        let clone2 = clone_dir.join("code_sign_clone.123456");
        fs::create_dir_all(&clone1).unwrap();
        fs::create_dir_all(&clone2).unwrap();
        fs::write(clone1.join("Google Chrome"), vec![0u8; 100]).unwrap();
        fs::write(clone2.join("Google Chrome"), vec![0u8; 100]).unwrap();

        let cfg = Config {
            app_cache_roots: vec![root],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        let paths: Vec<_> = jobs.into_iter().map(|j| match j {
            ScanJob::Measure { path, .. } => path,
            ScanJob::Hunt(p) => p,
        }).collect();

        assert!(!paths.contains(&clone_dir), "parent com.google.Chrome.code_sign_clone must not be candidate");
        assert!(paths.contains(&clone1), "clone1 must be an independent leaf candidate");
        assert!(paths.contains(&clone2), "clone2 must be an independent leaf candidate");
    }

    #[test]
    fn app_cache_isolates_claude_scratchpads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tmp");
        let claude_dir = root.join("claude-501");
        let proj_dir = claude_dir.join("-Users-paulo-software-demo");
        let sess1 = proj_dir.join("11111111-2222-3333-4444-555555555555");
        let sess2 = proj_dir.join("66666666-7777-8888-9999-000000000000");
        fs::create_dir_all(&sess1).unwrap();
        fs::create_dir_all(&sess2).unwrap();
        fs::write(sess1.join("scratchpad"), b"hello").unwrap();
        fs::write(sess2.join("scratchpad"), b"world").unwrap();

        let cfg = Config {
            app_cache_roots: vec![root],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        let paths: Vec<_> = jobs.into_iter().map(|j| match j {
            ScanJob::Measure { path, .. } => path,
            ScanJob::Hunt(p) => p,
        }).collect();

        assert!(!paths.contains(&claude_dir), "parent claude-501 must not be candidate");
        assert!(!paths.contains(&proj_dir), "project dir inside claude-501 must not be candidate when sessions exist");
        assert!(paths.contains(&sess1), "sess1 must be an independent leaf candidate");
        assert!(paths.contains(&sess2), "sess2 must be an independent leaf candidate");
    }

    #[test]
    fn split_root_splits_containers_with_manifest_subprojects() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("software");
        let container = root.join("estrutura");
        let subproj = container.join("prumo");
        let target = subproj.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::write(subproj.join("Cargo.toml"), b"[package]\nname = \"prumo\"\nversion = \"0.1.0\"\n").unwrap();
        fs::write(target.join("CACHEDIR.TAG"), b"Signature: 8a477f597d28d172789f06886806bc55").unwrap();

        let cfg = Config {
            artifact_roots: vec![root],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        let measure_paths: Vec<_> = jobs.into_iter().filter_map(|j| match j {
            ScanJob::Measure { path, .. } => Some(path),
            ScanJob::Hunt(..) => None,
        }).collect();

        assert!(measure_paths.contains(&target), "target inside non-git container subproject must be promoted to Measure job");
    }

    #[test]
    fn split_root_promotes_monorepo_subproject_artifacts_to_measure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("software");
        let repo = root.join("forja");
        let subproj = repo.join("engine");
        let target = subproj.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(subproj.join("Cargo.toml"), b"[package]\nname = \"engine\"\nversion = \"0.1.0\"\n").unwrap();
        fs::write(target.join("CACHEDIR.TAG"), b"Signature: 8a477f597d28d172789f06886806bc55").unwrap();

        let cfg = Config {
            artifact_roots: vec![root],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        let measure_paths: Vec<_> = jobs.into_iter().filter_map(|j| match j {
            ScanJob::Measure { path, .. } => Some(path),
            ScanJob::Hunt(..) => None,
        }).collect();

        assert!(measure_paths.contains(&target), "target inside monorepo subproject must be promoted to Measure job");
    }

    #[test]
    fn measure_probe_sees_cargo_deps_bytes_despite_hundreds_of_fingerprints() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        // 600 tiny `.fingerprint` directories (alphabetically ahead of `deps` on APFS!)
        for i in 0..600 {
            let fp = target.join(format!("debug/.fingerprint/crate-{i:04}/invoked.timestamp"));
            fs::create_dir_all(fp.parent().unwrap()).unwrap();
            fs::write(&fp, b"ts").unwrap();
        }
        // Multi-megabyte rlib inside `debug/deps`
        let rlib = target.join("debug/deps/libbig.rlib");
        fs::create_dir_all(rlib.parent().unwrap()).unwrap();
        fs::write(&rlib, vec![0u8; 2 * 1024 * 1024]).unwrap();

        let probed = measure_probe(&target, Class::Artifact);
        assert!(
            probed.bytes >= 2 * 1024 * 1024,
            "probe must reach debug/deps without starving in .fingerprint, got {} B",
            probed.bytes
        );
    }

    #[test]
    fn salvage_cargo_target_extracts_intermediates_and_preserves_running_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("software");
        let target = root.join("caixote/target");
        mk(&target.join("debug/caixote-api"), 500, 10);
        mk(&target.join("debug/deps/libheavy.rlib"), 10_000, 10);
        mk(&target.join("debug/incremental/s1/part.o"), 4_000, 10);
        mk(&target.join("debug/build/serde-123/out"), 2_000, 10);
        mk(&target.join("aarch64-unknown-linux-musl/release/deps/libmusl.rlib"), 8_000, 10);

        let cfg = Config {
            artifact_roots: vec![root],
            app_cache_roots: vec![],
            worktree_repos: vec![],
            ..Config::default()
        };

        let sub = salvage_cargo_target_subcandidates(&cfg, &target, &|p| {
            p == target.join("debug")
        });
        let paths: HashSet<PathBuf> = sub.iter().map(|c| c.path.clone()).collect();
        assert!(paths.contains(&target.join("debug/deps")), "{paths:?}");
        assert!(paths.contains(&target.join("debug/incremental")), "{paths:?}");
        assert!(paths.contains(&target.join("debug/build")), "{paths:?}");
        assert!(paths.contains(&target.join("aarch64-unknown-linux-musl")), "{paths:?}");
        assert!(
            !paths.contains(&target.join("debug/caixote-api"))
                && !paths.contains(&target.join("debug")),
            "running daemon binary in target/debug must NEVER be included in salvage: {paths:?}"
        );
    }

    #[test]
    fn list_jobs_orders_artifact_measures_ahead_of_app_cache_measures() {
        let tmp = tempfile::tempdir().unwrap();
        let sw = tmp.path().join("software");
        let caches = tmp.path().join("Caches");
        fs::create_dir_all(sw.join("proj/target")).unwrap();
        fs::create_dir_all(caches.join("com.apple.Safari")).unwrap();

        let cfg = Config {
            artifact_roots: vec![sw.clone()],
            app_cache_roots: vec![caches.clone()],
            worktree_repos: vec![],
            ..Config::default()
        };
        let jobs = list_jobs(&cfg, None);
        let first_artifact = jobs
            .iter()
            .position(|j| matches!(j, ScanJob::Measure { class: Class::Artifact, .. }))
            .expect("artifact measure job");
        let first_cache = jobs
            .iter()
            .position(|j| matches!(j, ScanJob::Measure { class: Class::AppCache, .. }))
            .expect("cache measure job");
        assert!(first_artifact < first_cache, "Artifact Measure jobs must precede AppCache Measure jobs");
    }

    #[test]
    fn worktree_containers_expose_internal_artifacts_while_pruning_claude_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let sw = tmp.path().join("software");
        let repo = sw.join("railway/mono");
        fs::create_dir_all(repo.join(".git")).unwrap();

        // Non-worktree .claude metadata (even with a fake node_modules name inside projects) is pruned
        mk(&repo.join(".claude/projects/session-1/node_modules/fake.js"), 500, 30);

        // Worktrees inside .claude/worktrees and .pr-worktrees have real internal artifacts
        let wt1_nm = repo.join(".claude/worktrees/wt-alpha/node_modules");
        let wt2_nm = repo.join(".pr-worktrees/pr-123/node_modules");
        mk(&wt1_nm.join("pkg/index.js"), 4_000, 20);
        mk(&wt2_nm.join("pkg/index.js"), 6_000, 20);

        // Deep subproject target (depth 4 inside repo: sdk/rust/cli/target) + .lake + .dSYM + target-*
        let deep_target = repo.join("sdk/rust/cli/target");
        let lake_dir = repo.join("formal/lean/.lake");
        let dsym_dir = repo.join("proof/fuzz_target.dSYM");
        let custom_target = repo.join("engine/target-kernel");
        mk(&deep_target.join("debug/lib.rlib"), 8_000, 15);
        mk(&lake_dir.join("build/lib.olean"), 5_000, 15);
        mk(&dsym_dir.join("Contents/Resources/DWARF/fuzz_target"), 7_000, 15);
        mk(&custom_target.join("debug/kern.rlib"), 9_000, 15);

        let cfg = Config {
            artifact_roots: vec![sw],
            app_cache_roots: vec![],
            worktree_repos: vec![],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        let measure_paths: HashSet<PathBuf> = jobs
            .into_iter()
            .filter_map(|j| match j {
                ScanJob::Measure { path, class: Class::Artifact } => Some(path),
                _ => None,
            })
            .collect();

        assert!(measure_paths.contains(&wt1_nm), "node_modules inside .claude/worktrees/<wt> must be promoted");
        assert!(measure_paths.contains(&wt2_nm), "node_modules inside .pr-worktrees/<wt> must be promoted");
        assert!(measure_paths.contains(&deep_target), "depth-4 sdk/rust/cli/target must be promoted");
        assert!(measure_paths.contains(&lake_dir), ".lake directory must be promoted");
        assert!(measure_paths.contains(&dsym_dir), ".dSYM directory must be promoted");
        assert!(measure_paths.contains(&custom_target), "target-kernel directory must be promoted");

        let scanned = scan_inprocess(&cfg, None, true);
        let scanned_paths: HashSet<PathBuf> = scanned.into_iter().map(|c| c.path).collect();
        assert!(scanned_paths.contains(&wt1_nm));
        assert!(scanned_paths.contains(&wt2_nm));
        assert!(scanned_paths.contains(&deep_target));
        assert!(scanned_paths.contains(&lake_dir));
        assert!(scanned_paths.contains(&dsym_dir));
        assert!(scanned_paths.contains(&custom_target));
        assert!(
            !scanned_paths.contains(&repo.join(".claude/projects/session-1/node_modules")),
            "non-worktree .claude metadata must remain strictly pruned"
        );
    }

    #[test]
    fn list_jobs_respects_fanout_and_budget_on_wide_trees_while_promoting_shallow_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let sw = tmp.path().join("software");

        // Wide data-bucket repo (> 64 non-artifact subdirs at depth 1) with a shallow `target`
        // AND a deep hidden `target` inside one of the >64 wide buckets (which must NOT be descended)
        let wide_repo = sw.join("wide_repo");
        fs::create_dir_all(wide_repo.join(".git")).unwrap();
        mk(&wide_repo.join("target/debug/app.rlib"), 4_000, 10);
        for i in 0..80 {
            let bucket = wide_repo.join(format!("shard-{i:03}/sub/target"));
            fs::create_dir_all(&bucket).unwrap();
        }

        // Shallow subproject targets in a normal repo still promote
        let mono = sw.join("mono");
        fs::create_dir_all(mono.join(".git")).unwrap();
        let deep_target = mono.join("sdk/rust/cli/target");
        let lake_dir = mono.join("formal/lean/.lake");
        let dsym_dir = mono.join("proof/harness.dSYM");
        let wt_nm = mono.join(".claude/worktrees/wt-1/node_modules");
        mk(&deep_target.join("debug/lib.rlib"), 4_000, 10);
        mk(&lake_dir.join("build/mod.olean"), 4_000, 10);
        mk(&dsym_dir.join("Contents/Resources/DWARF/harness"), 4_000, 10);
        mk(&wt_nm.join("pkg/index.js"), 4_000, 10);

        let cfg = Config {
            artifact_roots: vec![sw],
            app_cache_roots: vec![],
            worktree_repos: vec![],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        let measure_paths: HashSet<PathBuf> = jobs
            .into_iter()
            .filter_map(|j| match j {
                ScanJob::Measure { path, class: Class::Artifact } => Some(path),
                _ => None,
            })
            .collect();

        assert!(measure_paths.contains(&wide_repo.join("target")), "top-level target promoted even in wide repo");
        assert!(
            !measure_paths.contains(&wide_repo.join("shard-000/sub/target")),
            "wide >64 fanout tree must not be descended synchronously in list_jobs"
        );
        assert!(measure_paths.contains(&deep_target));
        assert!(measure_paths.contains(&lake_dir));
        assert!(measure_paths.contains(&dsym_dir));
        assert!(measure_paths.contains(&wt_nm));
    }

    #[test]
    fn darwin_var_folders_traverses_readonly_root_and_bucket_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let var_folders = tmp.path().join("var/folders");
        let bucket = var_folders.join("q_");
        let user_hash = bucket.join("5tskc6890_z2pk73666wb_m40000gn");
        let temp_dir = user_hash.join("T");
        let x_dir = user_hash.join("X");
        let cand_t = temp_dir.join("triplas_partes_dead");
        let clone_leaf = x_dir.join("com.google.Chrome.code_sign_clone/code_sign_clone.ABC123");

        fs::create_dir_all(&cand_t).unwrap();
        fs::create_dir_all(&clone_leaf).unwrap();
        fs::write(cand_t.join("part.parquet"), vec![0u8; 256]).unwrap();
        fs::write(clone_leaf.join("Google Chrome"), vec![0u8; 256]).unwrap();

        // Simulate `root:wheel 0555/0755` read-only parent buckets (`/private/var/folders` and `q_`)
        fs::set_permissions(&bucket, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&var_folders, fs::Permissions::from_mode(0o555)).unwrap();

        let cfg = Config {
            artifact_roots: vec![],
            app_cache_roots: vec![var_folders.clone()],
            worktree_repos: vec![],
            ..Config::default()
        };

        let jobs = list_jobs(&cfg, None);
        let paths: HashSet<PathBuf> = jobs
            .into_iter()
            .map(|j| match j {
                ScanJob::Measure { path, .. } | ScanJob::Hunt(path) => path,
            })
            .collect();

        // Restore writable bits before tempdir drops
        fs::set_permissions(&var_folders, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&bucket, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(paths.contains(&cand_t), "writable candidate in T/ must be discovered through read-only parents");
        assert!(paths.contains(&clone_leaf), "writable Chrome clone leaf in X/ must be discovered through read-only parents");
    }

    #[test]
    fn caixote_target_rfc_dirs_classify_as_cargo_artifact() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("caixote-target-rfc0575");
        fs::create_dir_all(target_dir.join("debug")).unwrap();
        let names: HashSet<&str> = ["target", "node_modules"].into_iter().collect();

        assert!(is_artifact_candidate_dir(&target_dir, &names));
        assert!(is_cargo_target_dir(&target_dir));

        let cfg = Config {
            artifact_roots: vec![],
            app_cache_roots: vec![tmp.path().to_path_buf()],
            worktree_repos: vec![],
            ..Config::default()
        };
        let jobs = list_jobs(&cfg, None);
        assert!(jobs.iter().any(|j| matches!(
            j,
            ScanJob::Measure { path, class: Class::Artifact } if path == &target_dir
        )));
    }
}
