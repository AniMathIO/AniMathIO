//! Heap-flatness regression test for repeated `.amio` save/load round trips.
//!
//! Run with `cargo test -p animathio-format --test leak_cycles`.
use animathio_core::{
    Clip, ClipId, ClipKind, Command, FrameRate, Project, Time, TimeRange, Track, TrackId,
};
use animathio_format::{Limits, read_amio, write_amio};
use std::collections::BTreeMap;
use std::io::Cursor;

const SAVE_LOAD_CYCLES: usize = 300;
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

fn sample_project() -> Project {
    let mut project = Project::new(FrameRate::new(24, 1).unwrap());
    for id in 0..2_usize {
        Command::AddTrack {
            track: Track::new(TrackId(id as u64), format!("track {id}")),
            index: id,
        }
        .apply(&mut project)
        .unwrap();
    }
    for id in 0..16_u64 {
        Command::AddClip {
            track: TrackId(id % 2),
            clip: Clip::new(
                ClipId(id),
                ClipKind::Plugin {
                    plugin_id: "org.animathio.test@1".into(),
                    params: serde_json::json!({ "text": format!("clip {id}") }),
                },
                TimeRange::new(
                    Time(i64::try_from(id * 40).unwrap()),
                    Time(i64::try_from(id * 40 + 30).unwrap()),
                )
                .unwrap(),
            ),
        }
        .apply(&mut project)
        .unwrap();
    }
    project
}

fn save_load(project: &Project) -> usize {
    let assets = BTreeMap::new();
    let mut writer = Cursor::new(Vec::new());
    write_amio(&mut writer, project, &assets).expect("write amio");
    let raw = writer.into_inner();
    let bundle = read_amio(Cursor::new(raw.as_slice()), Limits::default()).expect("read amio");
    assert_eq!(bundle.project, *project, "round trip is lossless");
    raw.len()
}

#[test]
fn repeated_save_load_cycles_keep_heap_flat() {
    let project = sample_project();
    let expected_len = save_load(&project);

    #[cfg(target_os = "linux")]
    let baseline = rss_anon_bytes();

    for _ in 0..SAVE_LOAD_CYCLES {
        assert_eq!(save_load(&project), expected_len, "stable size");
    }

    #[cfg(target_os = "linux")]
    {
        let final_rss = rss_anon_bytes();
        let growth = final_rss.saturating_sub(baseline);
        assert!(
            growth <= MAX_RSS_GROWTH_BYTES,
            "anonymous RSS grew by {growth} B over {SAVE_LOAD_CYCLES} save/load round trips \
             (baseline {baseline} B, final {final_rss} B, cap {MAX_RSS_GROWTH_BYTES} B)"
        );
    }
}
