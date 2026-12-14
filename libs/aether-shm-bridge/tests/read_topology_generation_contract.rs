use std::path::{Path, PathBuf};
use std::sync::Arc;

use aether_ports::{PortErrorKind, PortResult};
use aether_shm_bridge::{
    ChannelHealthManifest, ChannelPointManifest, ShmChannelHealthWriterHandle, ShmClientConfig,
    ShmReadTopologyGeneration, ShmRuntimeConfig, ShmWriterHandle, SlotSource,
    begin_topology_publication, commit_topology_publication, topology_commit_path_from_shm,
};
use arc_swap::ArcSwap;

fn point_manifest(entries: &[(u32, [u32; 4])]) -> Arc<ChannelPointManifest> {
    Arc::new(ChannelPointManifest::dense_test_fixture(
        entries.iter().copied(),
    ))
}

fn health_manifest(channel_ids: &[u32]) -> Arc<ChannelHealthManifest> {
    Arc::new(ChannelHealthManifest::test_fixture(
        channel_ids.iter().copied(),
    ))
}

fn paths() -> std::io::Result<(tempfile::TempDir, PathBuf, PathBuf)> {
    let directory = tempfile::tempdir()?;
    let points = directory.path().join("live.shm");
    let health = directory.path().join("health.shm");
    Ok((directory, points, health))
}

fn create_point_writer(
    path: &Path,
    points: &Arc<ChannelPointManifest>,
    epoch: u64,
) -> PortResult<ShmWriterHandle> {
    ShmWriterHandle::create(
        ShmRuntimeConfig::new(path, 32),
        Arc::clone(points),
        None,
        None,
        epoch,
    )
}

// Commit separately so tests can exercise an incomplete publication.
fn write_planes(
    point_path: &Path,
    health_path: &Path,
    points: &Arc<ChannelPointManifest>,
    health: &Arc<ChannelHealthManifest>,
    epoch: u64,
) -> PortResult<(ShmWriterHandle, ShmChannelHealthWriterHandle)> {
    let writer = create_point_writer(point_path, points, epoch)?;
    let status = ShmChannelHealthWriterHandle::create(health_path, Arc::clone(health), epoch)?;
    Ok((writer, status))
}

fn open_reader(
    point_path: &Path,
    health_path: &Path,
    points: &Arc<ChannelPointManifest>,
    health: &Arc<ChannelHealthManifest>,
) -> PortResult<ShmReadTopologyGeneration> {
    ShmReadTopologyGeneration::open(
        ShmClientConfig::new(point_path, points.layout_hash()),
        ShmClientConfig::new(health_path, health.layout_hash()),
        Arc::clone(points),
        Arc::clone(health),
    )
}

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn validated_reader_generation_opens_only_when_both_planes_match() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 1, 0, 0])]);
    let health = health_manifest(&[7]);

    let epoch = 2;
    let (point_writer, health_writer) =
        write_planes(&point_path, &health_path, &points, &health, epoch)?;
    commit_topology_publication(&point_path, &health_path, epoch)?;
    let now_ms = aether_shm_bridge::timestamp_ms();
    point_writer
        .generation()
        .ok_or("point generation")?
        .acquisition_writer()
        .update_heartbeat(now_ms);
    health_writer.update_heartbeat(now_ms)?;

    let generation = open_reader(&point_path, &health_path, &points, &health)?;

    assert_eq!(
        generation.point_manifest().layout_hash(),
        points.layout_hash()
    );
    assert_eq!(
        generation.health_manifest().layout_hash(),
        health.layout_hash()
    );
    assert_eq!(generation.point_source().slot_count()?, 2);
    assert!(generation.channel_health().read_channel(7)?.is_none());
    Ok(())
}

#[test]
fn publication_guard_allocates_after_durable_and_partial_plane_epochs() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);

    let (point_writer, _health_writer) =
        write_planes(&point_path, &health_path, &points, &health, 900)?;
    commit_topology_publication(&point_path, &health_path, 900)?;

    point_writer.rebuild(points, 950)?;

    let mut publication = begin_topology_publication(&point_path)?;
    let next_epoch = publication.next_publication_epoch(&health_path)?;

    assert_eq!(next_epoch, 951);
    Ok(())
}

#[test]
fn durable_publication_epoch_cannot_be_reused() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);

    let (point_writer, health_writer) =
        write_planes(&point_path, &health_path, &points, &health, 1_000)?;
    commit_topology_publication(&point_path, &health_path, 1_000)?;

    drop(point_writer);
    drop(health_writer);
    let (_restarted_point, _restarted_health) =
        write_planes(&point_path, &health_path, &points, &health, 1_000)?;

    let error = commit_topology_publication(&point_path, &health_path, 1_000)
        .expect_err("the durable epoch must never be committed twice");
    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert!(error.to_string().contains("reuse"));
    Ok(())
}

#[test]
fn durable_publication_epoch_cannot_move_backwards() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);

    let (point_writer, health_writer) =
        write_planes(&point_path, &health_path, &points, &health, 1_000)?;
    commit_topology_publication(&point_path, &health_path, 1_000)?;
    drop(point_writer);
    drop(health_writer);

    let (_rolled_back_point, _rolled_back_health) =
        write_planes(&point_path, &health_path, &points, &health, 900)?;

    let error = commit_topology_publication(&point_path, &health_path, 900)
        .expect_err("the durable epoch must be monotonic");
    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert!(error.to_string().contains("roll back"));
    Ok(())
}

#[test]
fn publication_epoch_exhaustion_and_aliased_planes_fail_before_commit() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);
    let (_point_writer, _health_writer) =
        write_planes(&point_path, &health_path, &points, &health, u64::MAX - 1)?;

    let mut publication = begin_topology_publication(&point_path)?;
    let exhausted = publication
        .next_publication_epoch(&health_path)
        .expect_err("reserved maximum epoch must not be allocated");
    assert_eq!(exhausted.kind(), PortErrorKind::InvalidData);
    drop(publication);

    let aliased = commit_topology_publication(&point_path, &point_path, u64::MAX - 1)
        .expect_err("one file cannot witness both SHM planes");
    assert_eq!(aliased.kind(), PortErrorKind::InvalidData);
    Ok(())
}

#[test]
fn partial_dual_plane_publication_is_never_accepted_as_a_reader_generation() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let old_points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let old_health = health_manifest(&[7]);
    let new_points = point_manifest(&[(7, [1, 0, 0, 0]), (9, [1, 0, 0, 0])]);
    let new_health = health_manifest(&[7, 9]);

    let (point_writer, _health_writer) =
        write_planes(&point_path, &health_path, &old_points, &old_health, 10)?;
    commit_topology_publication(&point_path, &health_path, 10)?;
    point_writer.rebuild(Arc::clone(&new_points), 12)?;

    let error = open_reader(&point_path, &health_path, &new_points, &new_health)
        .expect_err("mixed point/health generations must fail closed");

    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert!(error.is_retryable());
    Ok(())
}

/// The six services that swap read generations all do it as
/// `candidate.with_validated_authority(|| self.current.store(candidate))`, so
/// the guarantee they depend on is that a candidate which fails validation
/// never runs the closure — and therefore never replaces the live generation.
#[test]
fn failed_candidate_validation_never_runs_the_publish_closure() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let old_points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let old_health = health_manifest(&[7]);
    let new_points = point_manifest(&[(7, [1, 0, 0, 0]), (9, [1, 0, 0, 0])]);
    let new_health = health_manifest(&[7, 9]);
    let (point_writer, _health_writer) =
        write_planes(&point_path, &health_path, &old_points, &old_health, 20)?;
    commit_topology_publication(&point_path, &health_path, 20)?;
    let initial = Arc::new(open_reader(
        &point_path,
        &health_path,
        &old_points,
        &old_health,
    )?);
    let live = ArcSwap::new(initial);

    point_writer.rebuild(Arc::clone(&new_points), 22)?;
    let candidate = Arc::new(ShmReadTopologyGeneration::new_lazy(
        ShmClientConfig::new(&point_path, new_points.layout_hash()),
        ShmClientConfig::new(&health_path, new_health.layout_hash()),
        new_points,
        new_health,
    )?);

    let error = candidate
        .with_validated_authority(|| live.store(Arc::clone(&candidate)))
        .expect_err("partial physical publication must not advance the live generation");

    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert_eq!(
        live.load().point_manifest().layout_hash(),
        old_points.layout_hash()
    );
    assert_eq!(
        live.load().health_manifest().layout_hash(),
        old_health.layout_hash()
    );
    Ok(())
}

#[test]
fn composition_hash_mismatch_is_permanent_but_physical_lag_is_retryable() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);

    let error = ShmReadTopologyGeneration::new_lazy(
        ShmClientConfig::new(&point_path, points.layout_hash().wrapping_add(1)),
        ShmClientConfig::new(&health_path, health.layout_hash()),
        points,
        health,
    )
    .expect_err("composition-provided config and manifest must agree");

    assert_eq!(error.kind(), PortErrorKind::InvalidData);
    assert!(!error.is_retryable());
    Ok(())
}

#[test]
fn lazy_reader_generation_keeps_service_startup_independent_from_io() -> TestResult {
    let directory = tempfile::tempdir()?;
    let point_path = directory.path().join("missing-live.shm");
    let health_path = directory.path().join("missing-health.shm");
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);

    let generation = ShmReadTopologyGeneration::new_lazy(
        ShmClientConfig::new(&point_path, points.layout_hash()),
        ShmClientConfig::new(&health_path, health.layout_hash()),
        points,
        health,
    )?;

    let error = generation
        .point_source()
        .slot_count()
        .expect_err("missing io writer is a retryable read-time condition");
    assert_eq!(error.kind(), PortErrorKind::Unavailable);
    assert!(error.is_retryable());
    Ok(())
}

#[test]
fn coordinated_reader_requires_a_committed_common_publication_epoch() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);
    let epoch = 42;

    let (_point_writer, _health_writer) =
        write_planes(&point_path, &health_path, &points, &health, epoch)?;

    let lazy = ShmReadTopologyGeneration::new_lazy(
        ShmClientConfig::new(&point_path, points.layout_hash()),
        ShmClientConfig::new(&health_path, health.layout_hash()),
        Arc::clone(&points),
        Arc::clone(&health),
    )?;
    assert!(lazy.validate_layouts().is_err());
    assert_eq!(lazy.publication_epoch(), 0);
    let uncommitted = open_reader(&point_path, &health_path, &points, &health)
        .expect_err("matching files without a commit witness must fail closed");
    assert_eq!(uncommitted.kind(), PortErrorKind::Conflict);
    assert!(uncommitted.is_retryable());

    commit_topology_publication(&point_path, &health_path, epoch)?;
    let committed = open_reader(&point_path, &health_path, &points, &health)?;
    assert_eq!(committed.publication_epoch(), epoch);
    lazy.validate_layouts()?;
    assert_eq!(lazy.publication_epoch(), committed.publication_epoch());
    assert_eq!(
        lazy.point_writer_generation(),
        committed.point_writer_generation()
    );
    assert_eq!(
        lazy.health_writer_generation(),
        committed.health_writer_generation()
    );
    Ok(())
}

#[test]
fn matching_manifests_from_different_publication_epochs_are_rejected() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);

    let _point_writer = create_point_writer(&point_path, &points, 100)?;
    let _health_writer =
        ShmChannelHealthWriterHandle::create(&health_path, Arc::clone(&health), 102)?;

    let commit_error = commit_topology_publication(&point_path, &health_path, 102)
        .expect_err("different plane epochs must not be committed");
    assert_eq!(commit_error.kind(), PortErrorKind::Conflict);

    let read_error = open_reader(&point_path, &health_path, &points, &health)
        .expect_err("equal manifests do not prove a common publication");
    assert_eq!(read_error.kind(), PortErrorKind::Conflict);
    assert!(read_error.is_retryable());
    Ok(())
}

#[test]
fn stale_commit_witness_is_rejected_after_one_plane_is_republished() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);
    let committed_epoch = 200;

    let (point_writer, _health_writer) =
        write_planes(&point_path, &health_path, &points, &health, committed_epoch)?;
    commit_topology_publication(&point_path, &health_path, committed_epoch)?;

    point_writer.rebuild(Arc::clone(&points), 202)?;
    let error = open_reader(&point_path, &health_path, &points, &health)
        .expect_err("old witness must not authorize a republished point plane");

    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert!(error.is_retryable());
    Ok(())
}

#[test]
fn lazy_generation_cannot_read_a_point_plane_before_dual_plane_commit() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);
    let generation = ShmReadTopologyGeneration::new_lazy(
        ShmClientConfig::new(&point_path, points.layout_hash()),
        ShmClientConfig::new(&health_path, health.layout_hash()),
        Arc::clone(&points),
        health,
    )?;
    let point_writer = create_point_writer(&point_path, &points, 300)?;
    point_writer
        .generation()
        .ok_or("point generation")?
        .acquisition_writer()
        .update_heartbeat(aether_shm_bridge::timestamp_ms());

    let error = generation
        .point_source()
        .slot_count()
        .expect_err("uncommitted point plane must stay unreadable");
    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert!(error.is_retryable());
    Ok(())
}

#[test]
fn retained_generation_cannot_reconnect_across_a_same_layout_epoch_change() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);
    let (point_writer, health_writer) =
        write_planes(&point_path, &health_path, &points, &health, 400)?;
    commit_topology_publication(&point_path, &health_path, 400)?;
    let generation = ShmReadTopologyGeneration::open(
        ShmClientConfig::new(&point_path, points.layout_hash())
            .with_identity_check_interval(std::time::Duration::ZERO),
        ShmClientConfig::new(&health_path, health.layout_hash())
            .with_identity_check_interval(std::time::Duration::ZERO),
        Arc::clone(&points),
        Arc::clone(&health),
    )?;

    point_writer.rebuild(Arc::clone(&points), 402)?;
    health_writer.rebuild(health, 402)?;
    commit_topology_publication(&point_path, &health_path, 402)?;
    point_writer
        .generation()
        .ok_or("replacement point generation")?
        .acquisition_writer()
        .update_heartbeat(aether_shm_bridge::timestamp_ms());

    let error = generation
        .point_source()
        .slot_count()
        .expect_err("retained generation must not reconnect across epochs");
    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert!(error.is_retryable());
    assert_eq!(generation.publication_epoch(), 400);
    Ok(())
}

#[test]
fn retained_generation_rejects_a_committed_writer_pair_that_reuses_its_epoch() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);
    let epoch = 450;
    let (point_writer, health_writer) =
        write_planes(&point_path, &health_path, &points, &health, epoch)?;
    commit_topology_publication(&point_path, &health_path, epoch)?;
    let generation = open_reader(&point_path, &health_path, &points, &health)?;
    drop(point_writer);
    drop(health_writer);

    let (_replacement_point, _replacement_health) =
        write_planes(&point_path, &health_path, &points, &health, epoch)?;
    std::fs::remove_file(topology_commit_path_from_shm(&point_path))?;
    commit_topology_publication(&point_path, &health_path, epoch)?;

    let error = generation
        .validate_layouts()
        .expect_err("a retained generation must pin the exact committed writer pair");
    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert!(error.is_retryable());
    assert_eq!(generation.publication_epoch(), epoch);
    Ok(())
}

#[test]
fn retained_generation_rejects_an_uncommitted_writer_restart_that_reuses_its_epoch() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);
    let epoch = 500;
    let (point_writer, _health_writer) =
        write_planes(&point_path, &health_path, &points, &health, epoch)?;
    commit_topology_publication(&point_path, &health_path, epoch)?;
    let generation = ShmReadTopologyGeneration::open(
        ShmClientConfig::new(&point_path, points.layout_hash())
            .with_identity_check_interval(std::time::Duration::ZERO),
        ShmClientConfig::new(&health_path, health.layout_hash()),
        Arc::clone(&points),
        health,
    )?;
    drop(point_writer);

    let replacement = create_point_writer(&point_path, &points, epoch)?;
    replacement
        .generation()
        .ok_or("replacement point generation")?
        .acquisition_writer()
        .update_heartbeat(aether_shm_bridge::timestamp_ms());

    let error = generation
        .point_source()
        .slot_count()
        .expect_err("the old witness must pin the original writer generation too");
    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert!(error.is_retryable());
    Ok(())
}

#[test]
fn topology_commit_recovers_a_stale_staging_file_without_accumulating_orphans() -> TestResult {
    let (directory, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);
    let epoch = 700;
    let (_point_writer, _health_writer) =
        write_planes(&point_path, &health_path, &points, &health, epoch)?;
    let commit_path = topology_commit_path_from_shm(&point_path);
    let commit_name = commit_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("commit filename")?;
    let staging_path = commit_path.with_file_name(format!(".{commit_name}.staging"));
    std::fs::write(&staging_path, b"stale interrupted publication")?;

    commit_topology_publication(&point_path, &health_path, epoch)?;

    assert!(!staging_path.exists());
    let staging_files = std::fs::read_dir(directory.path())?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".staging"))
        .count();
    assert_eq!(staging_files, 0);
    Ok(())
}

#[test]
fn truncated_commit_witness_fails_closed_without_authorizing_matching_planes() -> TestResult {
    let (_dir, point_path, health_path) = paths()?;
    let points = point_manifest(&[(7, [1, 0, 0, 0])]);
    let health = health_manifest(&[7]);
    let epoch = 800;
    let (_point_writer, _health_writer) =
        write_planes(&point_path, &health_path, &points, &health, epoch)?;
    commit_topology_publication(&point_path, &health_path, epoch)?;
    std::fs::write(topology_commit_path_from_shm(&point_path), b"torn")?;

    let error = open_reader(&point_path, &health_path, &points, &health)
        .expect_err("a truncated final witness must fail closed");

    assert_eq!(error.kind(), PortErrorKind::Conflict);
    assert!(error.is_retryable());
    Ok(())
}
