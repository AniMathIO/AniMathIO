//! Heap-flatness regression test for repeated core work cycles.
//!
//! Every edit cycle must not retain memory: `History::default()` caps undo depth
//! at `DEFAULT_HISTORY_LIMIT` (500), so a long session's live heap must plateau,
//! and repeated `evaluate()` calls must not accumulate state. Run with:
//! `cargo test -p animathio-core --test leak_cycles`.
use animathio_core::{
    Clip, ClipId, ClipKind, Command, DEFAULT_HISTORY_LIMIT, FrameRate, History, Project,
    TICKS_PER_SECOND, Time, TimeRange, Track, TrackId, evaluate,
};

/// Edit cycles after warming up past the 500-entry default cap. With the cap
/// broken, 20,000 `Command` entries + their 512-byte payloads retain > 10 MiB.
const EDIT_CYCLES: usize = 20_000;
/// Allowed anonymous RSS growth over the measured cycles on Linux, in bytes.
#[cfg(target_os = "linux")]
const MAX_RSS_GROWTH_BYTES: usize = 2 * 1024 * 1024;

#[cfg(target_os = "linux")]
fn rss_anon_bytes() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("RssAnon:") {
            let kb: usize = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .expect("parse RssAnon KiB");
            return kb * 1024;
        }
    }
    panic!("RssAnon missing from /proc/self/status");
}

fn clip(id: u64, start: i64, end: i64) -> Clip {
    Clip::new(
        ClipId(id),
        ClipKind::Plugin {
            plugin_id: "org.animathio.test@1".into(),
            params: serde_json::json!({}),
        },
        TimeRange::new(Time(start), Time(end)).unwrap(),
    )
}

fn sample_project() -> Project {
    let mut project = Project::new(FrameRate::new(24, 1).unwrap());
    for id in 0..2_usize {
        Command::AddTrack {
            track: Track::new(TrackId(id as u64), "layer"),
            index: id,
        }
        .apply(&mut project)
        .unwrap();
    }
    for id in 0..8_u64 {
        Command::AddClip {
            track: TrackId(id % 2),
            clip: clip(
                id,
                i64::try_from(id * 40).unwrap(),
                i64::try_from(id * 40 + 30).unwrap(),
            ),
        }
        .apply(&mut project)
        .unwrap();
    }
    project
}

fn rename_edit(step: usize) -> Command {
    // ~512 B unique payload per edit so an uncapped stack blows past the RSS budget.
    Command::RenameTrack {
        id: TrackId(0),
        name: format!("layer-{step:08}-{}", "x".repeat(500)),
    }
}

#[test]
fn repeated_edit_and_evaluate_cycles_keep_heap_flat() {
    let mut project = sample_project();
    let mut history = History::default();
    assert_eq!(history.limit(), DEFAULT_HISTORY_LIMIT);

    // Warm up past the default cap and prime undo/redo stack capacity.
    let mut edit = 0_usize;
    for _ in 0..(DEFAULT_HISTORY_LIMIT * 2) {
        history
            .execute(&mut project, &rename_edit(edit))
            .expect("rename edit");
        edit += 1;
    }
    while history.undo(&mut project).expect("undo") {}
    while history.redo(&mut project).expect("redo") {}
    let scene = evaluate(&project, Time(TICKS_PER_SECOND));
    drop(scene);

    #[cfg(target_os = "linux")]
    let baseline = rss_anon_bytes();

    for cycle in 0..EDIT_CYCLES {
        history
            .execute(&mut project, &rename_edit(edit))
            .expect("rename edit");
        edit += 1;
        if cycle % 2 == 0 {
            assert!(history.undo(&mut project).expect("undo"));
            assert!(history.redo(&mut project).expect("redo"));
        }
        let scene = evaluate(
            &project,
            Time(i64::try_from(cycle % 8).expect("small index") * 40 + 10),
        );
        assert_ne!(scene.clips.len(), 0);
    }

    #[cfg(target_os = "linux")]
    {
        let final_rss = rss_anon_bytes();
        let growth = final_rss.saturating_sub(baseline);
        assert!(
            growth <= MAX_RSS_GROWTH_BYTES,
            "anonymous RSS grew by {growth} B over {EDIT_CYCLES} edit/evaluate cycles \
             (baseline {baseline} B, final {final_rss} B, cap {MAX_RSS_GROWTH_BYTES} B)"
        );
    }

    // Platform-independent depth check: draining undo must never exceed the 500-entry cap.
    let mut undo_depth = 0_usize;
    let mut probe_project = project.clone();
    let mut probe_history = history.clone();
    while probe_history.undo(&mut probe_project).expect("undo") {
        undo_depth += 1;
    }
    assert!(
        undo_depth <= DEFAULT_HISTORY_LIMIT,
        "undo depth {undo_depth} exceeded cap {DEFAULT_HISTORY_LIMIT}"
    );
}
