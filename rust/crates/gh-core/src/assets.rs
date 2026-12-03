//! Dataset manifest verification, staged promotion & rollback (`src/asset_setup.py`).
//! Orchestrates `DatasetSyncRunner` without depending on `gh-net`.

use crate::atomic_io;
use crate::config::HoyolabSyncConfig;
use crate::multimap::load_multimap_db;
use crate::npz::NpzArchive;
use crate::paths::{self, AppPaths};
use crate::traits::DatasetSyncRunner;
use crate::{CoreError, CoreResult};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zip::ZipArchive;

pub const REQUIRED_ASSETS: [&str; 3] = [
    "multimap_v4.json",
    "terrain_n2_v4.npz",
    "cave_masks_v4.npz",
];
pub const OPTIONAL_ASSETS: [&str; 1] = ["ui_anchors_v4.npz"];
pub const MANIFEST_FILENAME: &str = "manifest.json";
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

const DATASET_LANG: &str = "en-us";
const COOLDOWN: &str = ".lang_migration_cooldown.json";
const COOLDOWN_SECS: u64 = 6 * 60 * 60;
static MIGRATION: Mutex<()> = Mutex::new(());
static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataHealth {
    Ready,
    Missing,
    Corrupt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataStatus {
    pub ready: bool,
    pub data_dir: PathBuf,
    pub missing: Vec<String>,
    pub corrupted: Vec<String>,
    pub mismatched: Vec<String>,
    pub manifest_present: bool,
    pub source: String,
}

impl DataStatus {
    pub fn health(&self) -> DataHealth {
        if self.ready {
            DataHealth::Ready
        } else if !self.corrupted.is_empty() || !self.mismatched.is_empty() {
            DataHealth::Corrupt
        } else {
            DataHealth::Missing
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub md5: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetManifest {
    pub schema_version: u32,
    pub generated_at: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    pub files: BTreeMap<String, ManifestEntry>,
}

/// Convenience adapter allowing closures/functions to act as a `DatasetSyncRunner`.
pub struct ClosureSyncRunner<F>(pub F)
where
    F: Fn(&Path, &HoyolabSyncConfig) -> CoreResult<()> + Send + Sync;

impl<F> DatasetSyncRunner for ClosureSyncRunner<F>
where
    F: Fn(&Path, &HoyolabSyncConfig) -> CoreResult<()> + Send + Sync,
{
    fn check_online_map_versions(
        &self,
        _sync_cfg: &HoyolabSyncConfig,
        _local_versions: &BTreeMap<i32, String>,
    ) -> CoreResult<crate::traits::MapVersionCheckResult> {
        Ok(Default::default())
    }

    fn hydrate_into(&self, staging_dir: &Path, sync_cfg: &HoyolabSyncConfig) -> CoreResult<()> {
        (self.0)(staging_dir, sync_cfg)
    }
}

pub fn get_user_data_cache_dir() -> PathBuf {
    AppPaths::resolve().data_dir
}

pub fn get_default_bundle_data_dir() -> PathBuf {
    let app_paths = paths::resolve_paths();
    if let Some(dev_data) = app_paths.dev_data_dir {
        return dev_data;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        let installed_bundle = exe_dir.join("data");
        if installed_bundle.is_dir() {
            return installed_bundle;
        }
    }
    app_paths.data_dir
}

pub fn resolve_data_asset_in(filename: &str, bundle_dir: &Path, cache_dir: &Path) -> PathBuf {
    let bundle_candidate = bundle_dir.join(filename);
    if bundle_candidate.is_file() {
        return bundle_candidate;
    }
    let cache_candidate = cache_dir.join(filename);
    if cache_candidate.is_file() {
        return cache_candidate;
    }
    bundle_candidate
}

pub fn resolve_data_asset(filename: &str) -> PathBuf {
    resolve_data_asset_in(
        filename,
        &get_default_bundle_data_dir(),
        &get_user_data_cache_dir(),
    )
}

pub fn resolve_data_dir() -> PathBuf {
    let bundle_dir = get_default_bundle_data_dir();
    if verify_data_dir(&bundle_dir, &REQUIRED_ASSETS, false, "bundle").ready {
        return bundle_dir;
    }
    let cache_dir = get_user_data_cache_dir();
    if verify_data_dir(&cache_dir, &REQUIRED_ASSETS, false, "cache").ready {
        return cache_dir;
    }
    bundle_dir
}

pub fn compute_md5(path: &Path) -> CoreResult<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(format!("{digest:x}"))
}

pub fn validate_asset_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    match ext.as_str() {
        "json" => {
            let Ok(bytes) = std::fs::read(path) else {
                return false;
            };
            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                return false;
            };
            match val {
                Value::Object(map) => !map.is_empty(),
                Value::Array(arr) => !arr.is_empty(),
                _ => false,
            }
        }
        "npz" => {
            let Ok(file) = File::open(path) else {
                return false;
            };
            let Ok(mut archive) = ZipArchive::new(BufReader::new(file)) else {
                return false;
            };
            if archive.is_empty() {
                return false;
            }
            let mut npy_count = 0usize;
            for idx in 0..archive.len() {
                let Ok(mut entry) = archive.by_index(idx) else {
                    return false;
                };
                if entry.is_dir() {
                    continue;
                }
                let Ok(name) = entry.name() else {
                    return false;
                };
                if !name.ends_with(".npy") {
                    return false;
                }
                let mut magic = [0u8; 6];
                if entry.read_exact(&mut magic).is_err() || &magic != b"\x93NUMPY" {
                    return false;
                }
                npy_count += 1;
            }
            npy_count > 0
        }
        _ => true,
    }
}

pub fn read_manifest(data_dir: &Path) -> Option<AssetManifest> {
    let path = data_dir.join(MANIFEST_FILENAME);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<AssetManifest>(&raw).ok()
}

pub fn build_manifest(
    data_dir: &Path,
    required_assets: &[&str],
    optional_assets: &[&str],
    source: &str,
) -> CoreResult<AssetManifest> {
    let mut files = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for &name in required_assets.iter().chain(optional_assets.iter()) {
        if !seen.insert(name) {
            continue;
        }
        let path = data_dir.join(name);
        if path.is_file() {
            let size = std::fs::metadata(&path)?.len();
            let md5 = compute_md5(&path)?;
            files.insert(name.to_owned(), ManifestEntry { md5, size });
        }
    }

    Ok(AssetManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        generated_at: utc_now_iso8601(),
        source: source.to_owned(),
        lang: Some(DATASET_LANG.to_owned()),
        files,
    })
}

pub fn write_manifest(data_dir: &Path, manifest: &AssetManifest) -> CoreResult<PathBuf> {
    std::fs::create_dir_all(data_dir)?;
    let target = data_dir.join(MANIFEST_FILENAME);
    let mut json = serde_json::to_string_pretty(manifest)?;
    json.push('\n');
    atomic_io::write_bytes_atomic(&target, json.as_bytes())?;
    Ok(target)
}

pub fn verify_data_dir(
    data_dir: &Path,
    required_assets: &[&str],
    check_manifest: bool,
    source: &str,
) -> DataStatus {
    let manifest = if check_manifest {
        read_manifest(data_dir)
    } else {
        None
    };
    let manifest_present = manifest.is_some();

    let mut missing = Vec::new();
    let mut corrupted = Vec::new();
    let mut mismatched = Vec::new();

    for &name in required_assets {
        let asset_path = data_dir.join(name);
        if !asset_path.is_file() {
            missing.push(name.to_owned());
            continue;
        }
        if !validate_asset_file(&asset_path) {
            corrupted.push(name.to_owned());
            continue;
        }
        if let Some(m) = &manifest
            && let Some(entry) = m.files.get(name)
        {
            let expected = entry.md5.trim().to_ascii_lowercase();
            if !expected.is_empty() {
                match compute_md5(&asset_path) {
                    Ok(actual) if actual.eq_ignore_ascii_case(&expected) => {}
                    _ => mismatched.push(name.to_owned()),
                }
            }
        }
    }

    let ready = missing.is_empty() && corrupted.is_empty() && mismatched.is_empty();
    DataStatus {
        ready,
        data_dir: data_dir.to_path_buf(),
        missing,
        corrupted,
        mismatched,
        manifest_present,
        source: source.to_owned(),
    }
}

pub fn promote_staged_assets(pairs: &[(PathBuf, PathBuf)]) -> CoreResult<()> {
    struct PromotedRecord {
        dest: PathBuf,
        previous: PathBuf,
        had_previous: bool,
    }

    let mut promoted: Vec<PromotedRecord> = Vec::with_capacity(pairs.len());

    for (staged, dest) in pairs {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let file_name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| CoreError::InvalidArgument("destination missing filename".to_owned()))?;
        let previous = dest.with_file_name(format!(".{file_name}.previous"));
        if previous.exists() {
            remove_path(&previous)?;
        }

        let had_previous = dest.exists();
        if had_previous {
            atomic_io::replace_with_retry(
                dest,
                &previous,
                atomic_io::DEFAULT_REPLACE_RETRIES,
                atomic_io::DEFAULT_REPLACE_RETRY_DELAY,
            )?;
        }

        if let Err(err) = atomic_io::replace_with_retry(
            staged,
            dest,
            atomic_io::DEFAULT_REPLACE_RETRIES,
            atomic_io::DEFAULT_REPLACE_RETRY_DELAY,
        ) {
            if had_previous && previous.exists() && !dest.exists() {
                let _ = atomic_io::replace_with_retry(
                    &previous,
                    dest,
                    atomic_io::DEFAULT_REPLACE_RETRIES,
                    atomic_io::DEFAULT_REPLACE_RETRY_DELAY,
                );
            }
            for rec in promoted.into_iter().rev() {
                let _ = remove_path(&rec.dest);
                if rec.had_previous && rec.previous.exists() {
                    let _ = atomic_io::replace_with_retry(
                        &rec.previous,
                        &rec.dest,
                        atomic_io::DEFAULT_REPLACE_RETRIES,
                        atomic_io::DEFAULT_REPLACE_RETRY_DELAY,
                    );
                }
            }
            return Err(err);
        }

        promoted.push(PromotedRecord {
            dest: dest.clone(),
            previous,
            had_previous,
        });
    }

    for rec in promoted {
        if rec.previous.exists() {
            let _ = remove_path(&rec.previous);
        }
    }

    Ok(())
}

pub struct EnsureDataOptions<'a> {
    pub cache_dir: Option<&'a Path>,
    pub fallback_bundle_dir: Option<&'a Path>,
    pub required_assets: &'a [&'a str],
    pub auto_sync: bool,
    pub sync_cfg: &'a HoyolabSyncConfig,
}

impl<'a> EnsureDataOptions<'a> {
    pub fn with_defaults(sync_cfg: &'a HoyolabSyncConfig) -> Self {
        Self {
            cache_dir: None,
            fallback_bundle_dir: None,
            required_assets: &REQUIRED_ASSETS,
            auto_sync: true,
            sync_cfg,
        }
    }
}

struct StageDirGuard(PathBuf);

impl StageDirGuard {
    fn create_under(parent: &Path) -> CoreResult<Self> {
        std::fs::create_dir_all(parent)?;
        let pid = std::process::id();
        for _ in 0..256 {
            let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".genshin_helper_stage_{pid}_{seq}"));
            if !candidate.exists() {
                std::fs::create_dir_all(&candidate)?;
                return Ok(Self(candidate));
            }
        }
        Err(CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "failed to allocate unique staging directory",
        )))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn rename_dataset(from: &Path, to: &Path) -> CoreResult<()> {
    atomic_io::replace_with_retry(
        from,
        to,
        atomic_io::DEFAULT_REPLACE_RETRIES,
        Duration::from_millis(100),
    )
}

fn english_dataset_ready(dir: &Path) -> bool {
    // Unlike the generic cache verifier, require a manifest MD5 for every required file.
    read_manifest(dir).is_some_and(|manifest| {
        manifest.lang.as_deref() == Some(DATASET_LANG)
            && REQUIRED_ASSETS.iter().all(|name| {
                manifest
                    .files
                    .get(*name)
                    .is_some_and(|entry| !entry.md5.trim().is_empty())
            })
    }) && verify_data_dir(dir, &REQUIRED_ASSETS, true, "migration").ready
}

fn verify_no_dataset_loss(live: &Path, candidate: &Path) -> CoreResult<()> {
    fn masked_maps(dir: &Path) -> CoreResult<BTreeSet<i32>> {
        let masks = NpzArchive::read_file(&dir.join("cave_masks_v4.npz"))?;
        // The sync runner names cave masks <map_id>_<group_id>_<floor_id>.
        Ok(masks
            .keys()
            .filter_map(|key| key.split_once('_')?.0.parse().ok())
            .collect())
    }

    let live_db = load_multimap_db(&live.join("multimap_v4.json"))?;
    let candidate_db = load_multimap_db(&candidate.join("multimap_v4.json"))?;
    if candidate_db.maps.is_empty() {
        return Err(CoreError::InvalidData("migration has no maps".into()));
    }
    let live_masks = masked_maps(live)?;
    let candidate_masks = masked_maps(candidate)?;
    for (&id, map) in &live_db.maps {
        let Some(next) = candidate_db.map(id) else {
            return Err(CoreError::InvalidData(format!("migration lost map {id}")));
        };
        let lost = if !map.waypoints.is_empty() && next.waypoints.is_empty() {
            "waypoints"
        } else if !map.point_groups.is_empty() && next.point_groups.is_empty() {
            "point groups"
        } else if !live_db.floor_overlays_for_map(id).is_empty()
            && candidate_db.floor_overlays_for_map(id).is_empty()
        {
            "floor overlays"
        } else if live_masks.contains(&id) && !candidate_masks.contains(&id) {
            "cave masks"
        } else {
            continue;
        };
        return Err(CoreError::InvalidData(format!(
            "migration lost {lost} for map {id}"
        )));
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct MigrationFailure {
    failed_at: u64,
    error: String,
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn record_migration_failure(live: &Path, time: SystemTime, mut reason: String) -> String {
    let failure = MigrationFailure {
        failed_at: unix_seconds(time),
        error: reason.clone(),
    };
    if let Err(error) = atomic_io::write_json_atomic(&live.with_file_name(COOLDOWN), &failure) {
        reason.push_str(&format!("; could not save migration cooldown: {error}"));
    }
    reason
}

#[derive(Debug, PartialEq, Eq)]
pub enum StageDatasetStatus {
    Skipped,
    Staged,
    Failed { reason: String },
}

/// Download a replacement beside the live cache. Only call from a background worker;
/// `enabled` requires an actual successful startup version check and sync not disabled.
pub fn stage_english_dataset(
    live: &Path,
    enabled: bool,
    now: impl Fn() -> SystemTime,
    hydrate: impl FnOnce(&Path) -> CoreResult<()>,
) -> StageDatasetStatus {
    if !enabled {
        return StageDatasetStatus::Skipped;
    }
    let _guard = MIGRATION.lock().unwrap_or_else(|e| e.into_inner());
    let pending = live.with_added_extension("pending");
    if read_manifest(live).is_some_and(|m| m.lang.as_deref() == Some(DATASET_LANG))
        || !verify_data_dir(live, &REQUIRED_ASSETS, true, "cache").ready
        || english_dataset_ready(&pending)
    {
        return StageDatasetStatus::Skipped;
    }
    let marker = live.with_file_name(COOLDOWN);
    if std::fs::read(&marker)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<MigrationFailure>(&bytes).ok())
        .and_then(|failure| unix_seconds(now()).checked_sub(failure.failed_at))
        .is_some_and(|age| age < COOLDOWN_SECS)
    {
        return StageDatasetStatus::Skipped;
    }

    let stage = StageDirGuard(live.with_added_extension("pending.tmp"));
    let result: CoreResult<()> = (|| {
        remove_path(stage.path())?;
        std::fs::create_dir(stage.path())?;
        for name in OPTIONAL_ASSETS {
            let src = live.join(name);
            if validate_asset_file(&src) {
                std::fs::copy(src, stage.path().join(name))?;
            }
        }
        hydrate(stage.path())?;
        verify_no_dataset_loss(live, stage.path())?;
        let manifest = build_manifest(
            stage.path(),
            &REQUIRED_ASSETS,
            &OPTIONAL_ASSETS,
            "sync_hoyolab_data",
        )?;
        write_manifest(stage.path(), &manifest)?;
        if !english_dataset_ready(stage.path()) {
            return Err(CoreError::InvalidData(
                "staged English dataset failed verification".into(),
            ));
        }
        remove_path(&pending)?;
        rename_dataset(stage.path(), &pending)
    })();
    drop(stage);
    match result {
        Ok(()) => {
            let _ = remove_path(&marker);
            StageDatasetStatus::Staged
        }
        Err(error) => StageDatasetStatus::Failed {
            reason: record_migration_failure(live, now(), error.to_string()),
        },
    }
}

fn discard_pending_dataset(live: &Path, pending: &Path, mut reason: String) -> String {
    // Invalidate the manifest first in case a Windows handle blocks recursive deletion.
    let _ = remove_path(&pending.join(MANIFEST_FILENAME));
    if let Err(error) = remove_path(pending) {
        reason.push_str(&format!("; could not remove rejected dataset: {error}"));
    }
    record_migration_failure(live, SystemTime::now(), reason)
}

fn clean_stale_old_dirs(old: &Path) {
    let Some(name) = old.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let prefix = format!("{name}.");
    if let Ok(entries) = std::fs::read_dir(old.with_file_name(".")) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .is_some_and(|suffix| suffix.parse::<u64>().is_ok())
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                let _ = remove_path(&entry.path());
            }
        }
    }
}

fn move_old_aside(old: &Path) -> CoreResult<()> {
    for _ in 0..256 {
        let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let aside = old.with_added_extension(seq.to_string());
        match std::fs::symlink_metadata(&aside) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return rename_dataset(old, &aside);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(CoreError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a spare name for the old dataset",
    )))
}

#[derive(Debug, PartialEq, Eq)]
pub enum ApplyDatasetStatus {
    NoPending,
    Applied,
    RecoveredOld,
    KeptForRetry { reason: String },
    Discarded { reason: String },
    RestoredOld { reason: String },
}

fn apply_pending_dataset(live: &Path, required: &[&str]) -> ApplyDatasetStatus {
    let old = live.with_added_extension("old");
    let pending = live.with_added_extension("pending");
    clean_stale_old_dirs(&old);
    let ready = |dir| verify_data_dir(dir, required, true, "cache").ready;
    let restore_old = || -> CoreResult<()> {
        remove_path(live)?;
        rename_dataset(&old, live)
    };
    let mut recovered = false;
    let mut old_removal = Ok(());
    if old.exists() {
        if ready(live) {
            old_removal = remove_path(&old);
        } else if ready(&old) {
            if let Err(error) = restore_old() {
                return ApplyDatasetStatus::KeptForRetry {
                    reason: format!("could not recover previous dataset: {error}"),
                };
            }
            recovered = true;
        }
    }
    if !pending.exists() {
        return if recovered {
            ApplyDatasetStatus::RecoveredOld
        } else {
            ApplyDatasetStatus::NoPending
        };
    }
    let discard = |reason| ApplyDatasetStatus::Discarded {
        reason: discard_pending_dataset(live, &pending, reason),
    };
    if read_manifest(live).is_some_and(|m| m.lang.as_deref() == Some(DATASET_LANG)) {
        return discard("live dataset is already English".into());
    }
    if !english_dataset_ready(&pending) {
        return discard("pending dataset failed verification".into());
    }
    if let Err(error) = verify_no_dataset_loss(live, &pending) {
        return discard(error.to_string());
    }
    if let Err(remove_error) = old_removal.and_then(|()| remove_path(&old))
        && let Err(rename_error) = move_old_aside(&old)
    {
        return ApplyDatasetStatus::KeptForRetry {
            reason: format!(
                "could not clear the old dataset directory: {remove_error}; rename failed: {rename_error}"
            ),
        };
    }

    let mut saved_live = false;
    let mut promoted_pending = false;
    let swap: CoreResult<()> = (|| {
        if live.exists() {
            rename_dataset(live, &old)?;
            saved_live = true;
        }
        rename_dataset(&pending, live)?;
        promoted_pending = true;
        if !english_dataset_ready(live) {
            return Err(CoreError::InvalidData(
                "swapped dataset failed verification".into(),
            ));
        }
        Ok(())
    })();
    if let Err(error) = swap {
        let mut reason = format!("pending dataset swap failed: {error}");
        if saved_live && ready(&old) {
            match restore_old() {
                Ok(()) => {
                    return ApplyDatasetStatus::RestoredOld {
                        reason: discard_pending_dataset(live, &pending, reason),
                    };
                }
                Err(error) => {
                    reason.push_str(&format!("; could not restore previous dataset: {error}"));
                }
            }
        }
        let rejected = if promoted_pending { live } else { &pending };
        return ApplyDatasetStatus::Discarded {
            reason: discard_pending_dataset(live, rejected, reason),
        };
    }

    let _ = remove_path(&old);
    ApplyDatasetStatus::Applied
}

pub fn ensure_data_ready(
    opts: &EnsureDataOptions<'_>,
    sync_runner: Option<&dyn DatasetSyncRunner>,
) -> CoreResult<PathBuf> {
    ensure_data_ready_with_migration_status(opts, sync_runner, |_| {})
}

/// Like `ensure_data_ready`, but reports the startup swap result before cache selection.
pub fn ensure_data_ready_with_migration_status(
    opts: &EnsureDataOptions<'_>,
    sync_runner: Option<&dyn DatasetSyncRunner>,
    report_migration: impl FnOnce(ApplyDatasetStatus),
) -> CoreResult<PathBuf> {
    let target_cache = opts
        .cache_dir
        .map(PathBuf::from)
        .unwrap_or_else(get_user_data_cache_dir);

    report_migration(apply_pending_dataset(&target_cache, opts.required_assets));
    let cache_status = verify_data_dir(&target_cache, opts.required_assets, true, "cache");
    if cache_status.ready {
        return Ok(target_cache);
    }

    let bundle_dir = opts
        .fallback_bundle_dir
        .map(PathBuf::from)
        .unwrap_or_else(get_default_bundle_data_dir);
    let bundle_status = verify_data_dir(&bundle_dir, opts.required_assets, false, "bundle");
    if bundle_status.ready {
        return Ok(bundle_dir);
    }

    if !opts.auto_sync {
        return Err(CoreError::NotFound(format!(
            "required map assets unavailable in {} (missing={:?}, corrupted={:?}, mismatched={:?})",
            target_cache.display(),
            cache_status.missing,
            cache_status.corrupted,
            cache_status.mismatched
        )));
    }

    let runner = sync_runner.ok_or_else(|| {
        CoreError::InvalidArgument("auto_sync=true requires a DatasetSyncRunner".to_owned())
    })?;

    let cache_parent = target_cache
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&target_cache);
    let stage = StageDirGuard::create_under(cache_parent)?;

    // Seed valid assets from bundle_dir into staging directory
    for &name in opts
        .required_assets
        .iter()
        .chain(OPTIONAL_ASSETS.iter())
    {
        let src = bundle_dir.join(name);
        if validate_asset_file(&src) {
            let dst = stage.path().join(name);
            let _ = std::fs::copy(&src, &dst);
        }
    }

    runner.hydrate_into(stage.path(), opts.sync_cfg)?;

    let staged_status = verify_data_dir(stage.path(), opts.required_assets, false, "staged");
    if !staged_status.ready {
        return Err(CoreError::InvalidData(format!(
            "staged sync incomplete (missing={:?}, corrupted={:?})",
            staged_status.missing, staged_status.corrupted
        )));
    }

    let manifest = build_manifest(
        stage.path(),
        opts.required_assets,
        &OPTIONAL_ASSETS,
        "sync_hoyolab_data",
    )?;
    let staged_manifest = write_manifest(stage.path(), &manifest)?;

    std::fs::create_dir_all(&target_cache)?;
    let mut pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut seen = BTreeSet::new();
    for &name in opts.required_assets {
        if seen.insert(name) {
            pairs.push((stage.path().join(name), target_cache.join(name)));
        }
    }
    for &name in &OPTIONAL_ASSETS {
        if seen.insert(name) {
            let candidate = stage.path().join(name);
            if candidate.is_file() {
                pairs.push((candidate, target_cache.join(name)));
            }
        }
    }
    pairs.push((staged_manifest, target_cache.join(MANIFEST_FILENAME)));

    promote_staged_assets(&pairs)?;
    drop(stage);

    let final_status = verify_data_dir(&target_cache, opts.required_assets, true, "cache");
    if !final_status.ready {
        return Err(CoreError::InvalidData(format!(
            "promoted cache failed verification (missing={:?}, corrupted={:?}, mismatched={:?})",
            final_status.missing, final_status.corrupted, final_status.mismatched
        )));
    }

    Ok(target_cache)
}

fn remove_path(path: &Path) -> CoreResult<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn utc_now_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::npz::NpyArray;
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "gh_core_assets_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_sample_npz(path: &Path, key: &str, vals: Vec<i32>) {
        let mut archive = NpzArchive::new();
        let len = vals.len();
        archive.insert(key, NpyArray::from_i32(vec![len], vals).expect("arr"));
        archive.write_file_atomic(path).expect("write npz");
    }

    fn write_dataset(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("multimap_v4.json"),
            r#"{"maps":{"2":{"waypoints":[{"id":1}],"point_groups":[{"id":1,"floors":[{"id":1,"overlay":{"url":"mask"}}]}]},"7":{}}}"#,
        )
        .unwrap();
        write_sample_npz(&dir.join("terrain_n2_v4.npz"), "map_2_gray", vec![1]);
        write_sample_npz(&dir.join("cave_masks_v4.npz"), "2_1_1", vec![1]);
    }

    fn dataset_manifest(dir: &Path, english: bool) {
        let manifest = build_manifest(dir, &REQUIRED_ASSETS, &OPTIONAL_ASSETS, "test").unwrap();
        let mut json = serde_json::to_value(manifest).unwrap();
        if english {
            json["lang"] = "en-us".into();
        } else {
            json.as_object_mut().unwrap().remove("lang");
        }
        atomic_io::write_json_atomic(&dir.join(MANIFEST_FILENAME), &json).unwrap();
    }

    fn dataset_snapshot(dir: &Path) -> BTreeMap<PathBuf, String> {
        fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(root, &path, out);
                } else {
                    out.insert(
                        path.strip_prefix(root).unwrap().to_owned(),
                        compute_md5(&path).unwrap(),
                    );
                }
            }
        }
        let mut out = BTreeMap::new();
        visit(dir, dir, &mut out);
        out
    }

    fn start_with_cache(data: &Path) -> CoreResult<PathBuf> {
        ensure_data_ready(
            &EnsureDataOptions {
                cache_dir: Some(data),
                fallback_bundle_dir: Some(&data.with_file_name("empty_bundle")),
                auto_sync: false,
                ..EnsureDataOptions::with_defaults(&HoyolabSyncConfig::default())
            },
            None,
        )
    }

    #[test]
    fn dataset_migration_offline_or_disabled_returns_live_without_attempting() {
        let base = StageDirGuard(make_temp_dir("offline"));
        let live = base.path().join("data");
        write_dataset(&live);
        dataset_manifest(&live, false);
        let before = dataset_snapshot(&live);
        assert_eq!(start_with_cache(&live).unwrap(), live);
        stage_english_dataset(&live, false, SystemTime::now, |_| panic!("disabled sync"));
        assert_eq!(dataset_snapshot(&live), before);
        assert!(!base.path().join(COOLDOWN).exists());
        assert!(!base.path().join("data.pending").exists());
    }

    #[test]
    fn dataset_migration_failure_cleans_stage_and_waits_six_hours() {
        let base = StageDirGuard(make_temp_dir("cooldown"));
        let live = base.path().join("data");
        write_dataset(&live);
        dataset_manifest(&live, false);
        let calls = AtomicUsize::new(0);
        let attempt = |secs| {
            stage_english_dataset(
                &live,
                true,
                || UNIX_EPOCH + std::time::Duration::from_secs(secs),
                |stage| {
                    assert_eq!(stage, base.path().join("data.pending.tmp"));
                    write_dataset(stage);
                    calls.fetch_add(1, Ordering::Relaxed);
                    Err(CoreError::Sync("injected network failure".into()))
                },
            );
        };
        attempt(100);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(!base.path().join("data.pending").exists());
        assert!(!base.path().join("data.pending.tmp").exists());
        let marker: Value =
            serde_json::from_slice(&std::fs::read(base.path().join(COOLDOWN)).unwrap()).unwrap();
        assert_eq!(marker["failed_at"], 100);
        let error = marker["error"].as_str().unwrap();
        assert!(error.contains("injected network failure"));
        attempt(100 + 6 * 3600 - 1);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        attempt(100 + 6 * 3600);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn dataset_migration_ignores_cooldown_from_the_future() {
        let base = StageDirGuard(make_temp_dir("future_cooldown"));
        let live = base.path().join("data");
        write_dataset(&live);
        dataset_manifest(&live, false);
        atomic_io::write_json_atomic(
            &base.path().join(COOLDOWN),
            &MigrationFailure {
                failed_at: 101,
                error: "failure before clock moved back".into(),
            },
        )
        .unwrap();
        stage_english_dataset(
            &live,
            true,
            || UNIX_EPOCH + Duration::from_secs(100),
            |stage| {
                write_dataset(stage);
                Ok(())
            },
        );
        assert!(english_dataset_ready(&live.with_added_extension("pending")));
    }

    macro_rules! dataset_cases {
        ($case:ident; $($test:ident => $input:literal),+ $(,)?) => {$ (
            #[test]
            fn $test() { $case($input); }
        )+};
    }

    dataset_cases!(reject_dataset_loss;
        dataset_migration_rejects_lost_map => "map",
        dataset_migration_rejects_lost_waypoints => "waypoints",
        dataset_migration_rejects_lost_point_groups => "point_groups",
        dataset_migration_rejects_lost_overlay => "overlay",
        dataset_migration_rejects_lost_mask => "mask",
    );

    fn reject_dataset_loss(loss: &str) {
        let base = StageDirGuard(make_temp_dir(loss));
        let live = base.path().join("data");
        write_dataset(&live);
        dataset_manifest(&live, false);
        let before = dataset_snapshot(&live);
        stage_english_dataset(&live, true, SystemTime::now, |stage| {
            assert!(!stage.join(MANIFEST_FILENAME).exists());
            write_dataset(stage);
            let mm = stage.join("multimap_v4.json");
            let mut db: Value = serde_json::from_slice(&std::fs::read(&mm)?)?;
            match loss {
                "map" => {
                    db["maps"].as_object_mut().unwrap().remove("7");
                }
                "waypoints" | "point_groups" => db["maps"]["2"][loss] = serde_json::json!([]),
                "overlay" => {
                    db["maps"]["2"]["point_groups"][0]["floors"][0]["overlay"] = Value::Null;
                }
                "mask" => write_sample_npz(&stage.join("cave_masks_v4.npz"), "7_1_1", vec![1]),
                _ => unreachable!(),
            }
            atomic_io::write_json_atomic(&mm, &db)
        });
        assert!(base.path().join(COOLDOWN).exists(), "{loss}");
        assert!(!base.path().join("data.pending").exists(), "{loss}");
        assert!(!base.path().join("data.pending.tmp").exists(), "{loss}");
        assert_eq!(dataset_snapshot(&live), before, "{loss}");
    }

    #[test]
    fn dataset_migration_stages_once_then_swaps_at_startup() {
        let base = StageDirGuard(make_temp_dir("success"));
        let live = base.path().join("data");
        let pending = base.path().join("data.pending");
        write_dataset(&live);
        dataset_manifest(&live, false);
        write_sample_npz(&live.join(OPTIONAL_ASSETS[0]), "anchors", vec![1]);
        let before = dataset_snapshot(&live);
        stage_english_dataset(&live, true, SystemTime::now, |stage| {
            write_dataset(stage);
            Ok(())
        });
        assert_eq!(dataset_snapshot(&live), before);
        assert!(verify_data_dir(&pending, &REQUIRED_ASSETS, true, "test").ready);
        assert!(pending.join(OPTIONAL_ASSETS[0]).is_file());
        assert!(!base.path().join("data.pending.tmp").exists());
        let staged = dataset_snapshot(&pending);
        let forbid = |_: &Path| panic!("must not redownload pending or fresh data");
        stage_english_dataset(&live, true, SystemTime::now, forbid);
        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert_eq!(dataset_snapshot(&live), staged);
        let manifest = std::fs::read_to_string(live.join(MANIFEST_FILENAME)).unwrap();
        assert!(manifest.contains("en-us"));
        assert!(!pending.exists());
        assert!(!base.path().join("data.old").exists());
        stage_english_dataset(&live, true, SystemTime::now, forbid);
        assert!(!base.path().join(COOLDOWN).exists());
    }

    #[test]
    fn dataset_migration_startup_swaps_verified_pending() {
        let base = StageDirGuard(make_temp_dir("swap"));
        let live = base.path().join("data");
        let pending = base.path().join("data.pending");
        write_dataset(&live);
        dataset_manifest(&live, false);
        write_dataset(&pending);
        dataset_manifest(&pending, true);
        let expected = dataset_snapshot(&pending);
        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert_eq!(dataset_snapshot(&live), expected);
        assert!(!pending.exists());
        assert!(!base.path().join("data.old").exists());
    }

    dataset_cases!(discard_bad_pending;
        dataset_migration_startup_discards_non_english_pending => "stale lang",
        dataset_migration_startup_discards_corrupt_pending => "bad md5",
        dataset_migration_startup_discards_pending_missing_md5 => "missing md5",
    );

    fn discard_bad_pending(fault: &str) {
        let base = StageDirGuard(make_temp_dir("bad_pending"));
        let live = base.path().join("data");
        let pending = base.path().join("data.pending");
        write_dataset(&live);
        dataset_manifest(&live, false);
        write_dataset(&pending);
        dataset_manifest(&pending, fault != "stale lang");
        if fault == "bad md5" {
            std::fs::write(pending.join("multimap_v4.json"), r#"{"maps":{}}"#).unwrap();
        } else if fault == "missing md5" {
            let mut manifest = read_manifest(&pending).unwrap();
            manifest.files.remove("multimap_v4.json");
            write_manifest(&pending, &manifest).unwrap();
        }
        let before = dataset_snapshot(&live);
        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert!(!pending.exists(), "{fault}");
        assert_eq!(dataset_snapshot(&live), before);
        assert!(base.path().join(COOLDOWN).is_file());
        stage_english_dataset(&live, true, SystemTime::now, |_| {
            panic!("discarded pending must not trigger an immediate download");
        });
    }

    #[test]
    fn dataset_migration_startup_discards_pending_when_live_is_english() {
        let base = StageDirGuard(make_temp_dir("english_live"));
        let live = base.path().join("data");
        let pending = base.path().join("data.pending");
        write_dataset(&live);
        write_dataset(&pending);
        write_sample_npz(&live.join("terrain_n2_v4.npz"), "map_2_gray", vec![2]);
        dataset_manifest(&live, true);
        dataset_manifest(&pending, true);
        let before = dataset_snapshot(&live);

        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert_eq!(dataset_snapshot(&live), before);
        assert!(!pending.exists());
    }

    #[test]
    fn dataset_migration_startup_rechecks_dataset_loss_against_current_live() {
        let base = StageDirGuard(make_temp_dir("changed_live"));
        let live = base.path().join("data");
        let pending = base.path().join("data.pending");
        write_dataset(&live);
        write_dataset(&pending);
        dataset_manifest(&pending, true);
        let mm = live.join("multimap_v4.json");
        let mut db: Value = serde_json::from_slice(&std::fs::read(&mm).unwrap()).unwrap();
        db["maps"]["9"] = serde_json::json!({});
        atomic_io::write_json_atomic(&mm, &db).unwrap();
        dataset_manifest(&live, false);
        let before = dataset_snapshot(&live);

        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert_eq!(dataset_snapshot(&live), before);
        assert!(!pending.exists());
        assert!(base.path().join(COOLDOWN).is_file());
    }

    #[test]
    fn dataset_migration_startup_cleans_up_renamed_old_dirs() {
        let base = StageDirGuard(make_temp_dir("stale_old"));
        let live = base.path().join("data");
        let stale = base.path().join("data.old.1");
        write_dataset(&live);
        dataset_manifest(&live, true);
        write_dataset(&stale);

        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert!(!stale.exists());
    }

    #[cfg(windows)]
    #[test]
    fn dataset_migration_startup_keeps_verified_pending_when_old_is_locked() {
        use std::os::windows::fs::OpenOptionsExt;

        let base = StageDirGuard(make_temp_dir("locked_old"));
        let live = base.path().join("data");
        let old = base.path().join("data.old");
        let pending = base.path().join("data.pending");
        write_dataset(&live);
        dataset_manifest(&live, false);
        write_dataset(&pending);
        dataset_manifest(&pending, true);
        std::fs::create_dir(&old).unwrap();
        let lock_file = old.join("locked");
        std::fs::write(&lock_file, b"locked").unwrap();
        let held = File::options()
            .read(true)
            .share_mode(3)
            .open(&lock_file)
            .unwrap();
        assert!(std::fs::remove_dir_all(&old).is_err());
        assert!(std::fs::rename(&old, base.path().join("probe")).is_err());
        let live_before = dataset_snapshot(&live);
        let pending_before = dataset_snapshot(&pending);

        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert!(english_dataset_ready(&pending));
        assert_eq!(dataset_snapshot(&pending), pending_before);
        assert_eq!(dataset_snapshot(&live), live_before);
        assert!(!base.path().join(COOLDOWN).exists());

        drop(held);
        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert_eq!(dataset_snapshot(&live), pending_before);
        assert!(!old.exists());
        assert!(!pending.exists());
    }

    dataset_cases!(recover_dataset;
        dataset_migration_startup_restores_missing_live_cache => "missing",
        dataset_migration_startup_restores_invalid_live_cache => "invalid",
        dataset_migration_startup_keeps_valid_live_and_removes_old => "valid",
    );

    fn recover_dataset(live_state: &str) {
        let base = StageDirGuard(make_temp_dir("recover"));
        let live = base.path().join("data");
        let old = base.path().join("data.old");
        write_dataset(&old);
        dataset_manifest(&old, false);
        if live_state != "missing" {
            std::fs::create_dir(&live).unwrap();
        }
        let before = if live_state == "valid" {
            write_dataset(&live);
            dataset_manifest(&live, true);
            dataset_snapshot(&live)
        } else {
            dataset_snapshot(&old)
        };
        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert_eq!(dataset_snapshot(&live), before, "{live_state}");
        assert!(!old.exists());
    }

    #[cfg(windows)]
    #[test]
    fn dataset_migration_startup_rolls_back_when_pending_rename_is_locked() {
        use std::os::windows::fs::OpenOptionsExt;

        let base = StageDirGuard(make_temp_dir("locked_pending"));
        let live = base.path().join("data");
        let pending = base.path().join("data.pending");
        write_dataset(&live);
        dataset_manifest(&live, false);
        write_dataset(&pending);
        dataset_manifest(&pending, true);
        // FILE_SHARE_READ | FILE_SHARE_WRITE, without FILE_SHARE_DELETE.
        let held = File::options()
            .read(true)
            .share_mode(3)
            .open(pending.join("multimap_v4.json"))
            .unwrap();
        assert!(std::fs::rename(&pending, base.path().join("probe")).is_err());
        let before = dataset_snapshot(&live);
        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert_eq!(dataset_snapshot(&live), before);
        assert!(!base.path().join("data.old").exists());
        assert!(base.path().join(COOLDOWN).is_file());
        drop(held);
        assert_eq!(start_with_cache(&live).unwrap(), live);
        assert!(!pending.exists());
        assert_eq!(dataset_snapshot(&live), before);
    }

    #[test]
    fn validate_asset_file_checks_json_and_npz() {
        let base = make_temp_dir("validate");

        let empty_json = base.join("empty.json");
        std::fs::write(&empty_json, "").expect("write");
        assert!(!validate_asset_file(&empty_json));

        let empty_obj = base.join("empty_obj.json");
        std::fs::write(&empty_obj, "{}").expect("write");
        assert!(!validate_asset_file(&empty_obj));

        let bad_json = base.join("bad.json");
        std::fs::write(&bad_json, "{bad").expect("write");
        assert!(!validate_asset_file(&bad_json));

        let good_json = base.join("good.json");
        std::fs::write(&good_json, r#"{"version":"4.0.0","maps":{}}"#).expect("write");
        assert!(validate_asset_file(&good_json));

        let bad_npz = base.join("not_zip.npz");
        std::fs::write(&bad_npz, b"plain bytes").expect("write");
        assert!(!validate_asset_file(&bad_npz));

        // Zip with non-.npy entry
        let wrong_ext_npz = base.join("wrong_ext.npz");
        {
            let file = File::create(&wrong_ext_npz).expect("create");
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("readme.txt", opts).expect("start");
            zw.write_all(b"hello").expect("write");
            zw.finish().expect("finish");
        }
        assert!(!validate_asset_file(&wrong_ext_npz));

        // Zip with .npy entry missing \x93NUMPY magic
        let bad_magic_npz = base.join("bad_magic.npz");
        {
            let file = File::create(&bad_magic_npz).expect("create");
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("arr.npy", opts).expect("start");
            zw.write_all(b"NOT_NUMPY_HEADER").expect("write");
            zw.finish().expect("finish");
        }
        assert!(!validate_asset_file(&bad_magic_npz));

        let valid_npz = base.join("valid.npz");
        write_sample_npz(&valid_npz, "payload", vec![1, 2, 3]);
        assert!(validate_asset_file(&valid_npz));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn promote_staged_assets_success_and_rollback() {
        let base = make_temp_dir("promote");
        let stage = base.join("stage");
        let dest = base.join("dest");
        std::fs::create_dir_all(&stage).expect("stage");
        std::fs::create_dir_all(&dest).expect("dest");

        // (a) Successful promotion
        std::fs::write(dest.join("a.txt"), "old-a").expect("old-a");
        std::fs::write(stage.join("a.txt"), "new-a").expect("new-a");
        std::fs::write(stage.join("b.txt"), "new-b").expect("new-b");

        promote_staged_assets(&[
            (stage.join("a.txt"), dest.join("a.txt")),
            (stage.join("b.txt"), dest.join("b.txt")),
        ])
        .expect("promote success");

        assert_eq!(std::fs::read_to_string(dest.join("a.txt")).unwrap(), "new-a");
        assert_eq!(std::fs::read_to_string(dest.join("b.txt")).unwrap(), "new-b");
        assert!(!dest.join(".a.txt.previous").exists());
        assert!(!dest.join(".b.txt.previous").exists());

        // (b) Failure on 3rd missing staged file triggers full rollback
        std::fs::write(dest.join("first.txt"), "orig-first").expect("orig-first");
        std::fs::write(dest.join("third.txt"), "orig-third").expect("orig-third");
        std::fs::write(stage.join("first.txt"), "bad-first").expect("bad-first");
        std::fs::write(stage.join("second.txt"), "bad-second").expect("bad-second");
        // stage/third.txt intentionally missing

        let err = promote_staged_assets(&[
            (stage.join("first.txt"), dest.join("first.txt")),
            (stage.join("second.txt"), dest.join("second.txt")),
            (stage.join("third.txt"), dest.join("third.txt")),
        ])
        .expect_err("must rollback on 3rd missing staged file");
        assert!(matches!(err, CoreError::Io(_)));

        assert_eq!(
            std::fs::read_to_string(dest.join("first.txt")).unwrap(),
            "orig-first"
        );
        assert!(!dest.join("second.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("third.txt")).unwrap(),
            "orig-third"
        );
        assert!(!dest.join(".first.txt.previous").exists());
        assert!(!dest.join(".third.txt.previous").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ensure_data_ready_bundle_hydration_cache_hit_and_tamper() {
        let base = make_temp_dir("ensure");
        let cache_dir = base.join("cache_data");
        let bundle_dir = base.join("bundle_data");
        let sync_cfg = HoyolabSyncConfig::default();

        // (a) Bundle fallback with auto_sync = false
        std::fs::create_dir_all(&bundle_dir).expect("bundle");
        std::fs::write(
            bundle_dir.join("multimap_v4.json"),
            r#"{"version":"v1","maps":{"2":{"name":"Teyvat"}}}"#,
        )
        .expect("mm");
        write_sample_npz(&bundle_dir.join("terrain_n2_v4.npz"), "arr", vec![1, 2]);
        write_sample_npz(&bundle_dir.join("cave_masks_v4.npz"), "arr", vec![3, 4]);

        let opts_bundle = EnsureDataOptions {
            cache_dir: Some(&cache_dir),
            fallback_bundle_dir: Some(&bundle_dir),
            required_assets: &REQUIRED_ASSETS,
            auto_sync: false,
            sync_cfg: &sync_cfg,
        };
        let resolved = ensure_data_ready(&opts_bundle, None).expect("bundle fallback");
        assert_eq!(resolved, bundle_dir);

        // (b) Empty bundle + auto_sync = true hydrates into cache_dir with 4 manifest entries
        let empty_bundle = base.join("empty_bundle");
        std::fs::create_dir_all(&empty_bundle).expect("empty bundle");
        let hydrate_calls = AtomicUsize::new(0);
        let runner = ClosureSyncRunner(|stage_dir, _cfg| {
            hydrate_calls.fetch_add(1, Ordering::SeqCst);
            std::fs::write(
                stage_dir.join("multimap_v4.json"),
                r#"{"version":"v2","maps":{"2":{"name":"Teyvat"}}}"#,
            )?;
            write_sample_npz(&stage_dir.join("terrain_n2_v4.npz"), "arr", vec![10, 20]);
            write_sample_npz(&stage_dir.join("cave_masks_v4.npz"), "arr", vec![30, 40]);
            write_sample_npz(&stage_dir.join("ui_anchors_v4.npz"), "arr", vec![50, 60]);
            Ok(())
        });

        let opts_sync = EnsureDataOptions {
            cache_dir: Some(&cache_dir),
            fallback_bundle_dir: Some(&empty_bundle),
            required_assets: &REQUIRED_ASSETS,
            auto_sync: true,
            sync_cfg: &sync_cfg,
        };
        let hydrated_dir = ensure_data_ready(&opts_sync, Some(&runner)).expect("hydrate");
        assert_eq!(hydrated_dir, cache_dir);
        assert_eq!(hydrate_calls.load(Ordering::SeqCst), 1);

        let manifest = read_manifest(&cache_dir).expect("manifest");
        assert_eq!(manifest.files.len(), 4);
        assert_eq!(serde_json::to_value(&manifest).unwrap()["lang"], "en-us");
        assert!(manifest.files.contains_key("ui_anchors_v4.npz"));

        // Cache hit on second call does NOT re-invoke runner
        let second = ensure_data_ready(&opts_sync, Some(&runner)).expect("cache hit");
        assert_eq!(second, cache_dir);
        assert_eq!(hydrate_calls.load(Ordering::SeqCst), 1);

        // (d) Tampering with multimap_v4.json is detected via mismatched
        std::fs::write(
            cache_dir.join("multimap_v4.json"),
            r#"{"version":"tampered","maps":{"2":{"name":"Teyvat"}}}"#,
        )
        .expect("tamper");
        let tampered_status = verify_data_dir(&cache_dir, &REQUIRED_ASSETS, true, "cache");
        assert!(!tampered_status.ready);
        assert_eq!(tampered_status.health(), DataHealth::Corrupt);
        assert_eq!(tampered_status.mismatched, vec!["multimap_v4.json"]);

        // (c) Clean install without optional ui_anchors_v4.npz or underground_db.json succeeds with 3 manifest entries
        let cache_no_opt = base.join("cache_no_opt");
        let runner_no_opt = ClosureSyncRunner(|stage_dir, _cfg| {
            std::fs::write(
                stage_dir.join("multimap_v4.json"),
                r#"{"version":"v3","maps":{"2":{"name":"Teyvat"}}}"#,
            )?;
            write_sample_npz(&stage_dir.join("terrain_n2_v4.npz"), "arr", vec![1]);
            write_sample_npz(&stage_dir.join("cave_masks_v4.npz"), "arr", vec![2]);
            Ok(())
        });
        let opts_no_opt = EnsureDataOptions {
            cache_dir: Some(&cache_no_opt),
            fallback_bundle_dir: Some(&empty_bundle),
            required_assets: &REQUIRED_ASSETS,
            auto_sync: true,
            sync_cfg: &sync_cfg,
        };
        ensure_data_ready(&opts_no_opt, Some(&runner_no_opt)).expect("no optional assets ok");
        let m3 = read_manifest(&cache_no_opt).expect("m3");
        assert_eq!(m3.files.len(), 3);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_data_asset_in_prefers_bundle_then_cache() {
        let base = make_temp_dir("resolve_in");
        let bundle = base.join("bundle");
        let cache = base.join("cache");
        std::fs::create_dir_all(&bundle).expect("bundle");
        std::fs::create_dir_all(&cache).expect("cache");

        std::fs::write(bundle.join("multimap_v4.json"), "{}").expect("b mm");
        std::fs::write(cache.join("multimap_v4.json"), "{}").expect("c mm");
        std::fs::write(cache.join("terrain_n2_v4.npz"), "z").expect("c t");

        assert_eq!(
            resolve_data_asset_in("multimap_v4.json", &bundle, &cache),
            bundle.join("multimap_v4.json")
        );
        assert_eq!(
            resolve_data_asset_in("terrain_n2_v4.npz", &bundle, &cache),
            cache.join("terrain_n2_v4.npz")
        );
        assert_eq!(
            resolve_data_asset_in("missing.npz", &bundle, &cache),
            bundle.join("missing.npz")
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
