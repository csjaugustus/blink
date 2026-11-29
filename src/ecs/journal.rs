//! A local journal of times blink's idea of where windows are and what is on
//! screen disagree, for `blink doctor` to summarise.
//!
//! Every few seconds the arrangement is checked for three kinds of anomaly:
//!
//! - `parked-visible`: a window of a workspace that is not on screen is in
//!   view, over the one that is;
//! - `misplaced`: a window of the workspace on screen is not where blink put it;
//! - `stranded`: a managed window is in no workspace at all.
//!
//! An anomaly is written down once it has lasted a whole check, and again when
//! it ends, so brief disagreements while windows are moving never show up.
//! Lines are JSON and carry the app's bundle identifier, never a window
//! title. The file is kept under [`MAX_JOURNAL_BYTES`] by rotating it.
//!
//! Inspired by spaceman's arrangement journal and `doctor`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bevy::ecs::hierarchy::ChildOf;
use bevy::ecs::query::{Has, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Query, Res, ResMut};
use bevy::math::IRect;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::config::Config;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::parking::in_view;
use crate::ecs::{
    ActiveWorkspaceMarker, Bounds, DockPosition, Position, RepositionMarker, ResizeMarker,
    Scrolling, Unmanaged,
};
use crate::manager::{Application, Display, Window};
use crate::platform::WinID;

/// How often the arrangement is checked.
pub(crate) const CHECK_EVERY: Duration = Duration::from_secs(3);
/// The journal is rotated once it grows past this.
const MAX_JOURNAL_BYTES: u64 = 4 * 1024 * 1024;
/// How far a window may be from where blink put it before it is misplaced.
const MISPLACED_POINTS: i32 = 4;
const JOURNAL_FILE_NAME: &str = "journal.jsonl";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum AnomalyKind {
    ParkedVisible,
    Misplaced,
    Stranded,
}

impl AnomalyKind {
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Self::ParkedVisible => "window of a hidden workspace in view",
            Self::Misplaced => "window not where blink put it",
            Self::Stranded => "managed window in no workspace",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Phase {
    Begin,
    End,
}

/// One line of the journal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Entry {
    /// Unix seconds.
    pub at: u64,
    pub kind: AnomalyKind,
    pub phase: Phase,
    pub window: WinID,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub app: String,
}

/// An anomaly seen at one check.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Anomaly {
    pub kind: AnomalyKind,
    pub window: WinID,
    pub app: String,
}

/// The anomalies being followed from one check to the next.
#[derive(Debug, Default, Resource)]
pub(crate) struct AnomalyTracker {
    /// Seen at the last check, and whether already written down.
    open: HashMap<(AnomalyKind, WinID), (String, bool)>,
}

impl AnomalyTracker {
    /// Takes in what one check found at unix time `at`, returning the lines to
    /// write: a begin for each anomaly seen a second time running, an end for
    /// each written-down anomaly that is gone.
    pub(crate) fn observe(&mut self, at: u64, seen: &HashSet<Anomaly>) -> Vec<Entry> {
        let mut entries = Vec::new();
        let current = seen
            .iter()
            .map(|anomaly| (anomaly.kind, anomaly.window))
            .collect::<HashSet<_>>();
        self.open.retain(|&(kind, window), (app, begun)| {
            let still = current.contains(&(kind, window));
            if !still && *begun {
                entries.push(Entry {
                    at,
                    kind,
                    phase: Phase::End,
                    window,
                    app: app.clone(),
                });
            }
            still
        });
        for anomaly in seen {
            match self.open.get_mut(&(anomaly.kind, anomaly.window)) {
                Some((_, begun)) if !*begun => {
                    *begun = true;
                    entries.push(Entry {
                        at,
                        kind: anomaly.kind,
                        phase: Phase::Begin,
                        window: anomaly.window,
                        app: anomaly.app.clone(),
                    });
                }
                Some(_) => (),
                None => {
                    self.open
                        .insert((anomaly.kind, anomaly.window), (anomaly.app.clone(), false));
                }
            }
        }
        entries.sort_by_key(|entry| (entry.kind, entry.window));
        entries
    }
}

/// Where the journal lives. Tests drive the real systems against a mocked
/// screen, so they have no journal: nothing of theirs may end up in the
/// user's.
pub(crate) fn journal_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    xdg::BaseDirectories::with_prefix("blink").get_state_file(JOURNAL_FILE_NAME)
}

/// Appends `entries` to the journal at `path`, first rotating it to `.1` if it
/// has grown too big.
pub(crate) fn append(path: &Path, entries: &[Entry]) -> std::io::Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_JOURNAL_BYTES) {
        fs::rename(path, path.with_extension("jsonl.1"))?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let mut lines = String::new();
    for entry in entries {
        lines.push_str(&serde_json::to_string(entry).map_err(std::io::Error::other)?);
        lines.push('\n');
    }
    file.write_all(lines.as_bytes())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

type CheckedWindows<'w, 's> = Query<
    'w,
    's,
    (
        bevy::ecs::entity::Entity,
        &'static mut Window,
        &'static Position,
        &'static Bounds,
        &'static ChildOf,
        Has<RepositionMarker>,
        Has<ResizeMarker>,
    ),
    (Without<Unmanaged>, Without<LayoutStrip>),
>;

/// Checks the arrangement against the screen and writes down what changed.
pub(crate) fn journal_arrangement(
    mut windows: CheckedWindows,
    strips: Query<(
        &LayoutStrip,
        Has<ActiveWorkspaceMarker>,
        Has<Scrolling>,
        &ChildOf,
    )>,
    displays: Query<(&Display, Option<&DockPosition>)>,
    apps: Query<&Application>,
    config: Res<Config>,
    mut tracker: ResMut<AnomalyTracker>,
) {
    let mut seen = HashSet::new();
    for (entity, mut window, Position(origin), Bounds(size), child_of, moving, resizing) in
        &mut windows
    {
        let app = apps
            .get(child_of.parent())
            .ok()
            .and_then(|app| app.bundle_id())
            .unwrap_or_default();
        let window_id = window.id();
        let anomaly = |kind| Anomaly {
            kind,
            window: window_id,
            app: app.clone(),
        };
        let Some((_, active, scrolling, strip_parent)) = strips
            .iter()
            .find(|(strip, _, _, _)| strip.contains(entity))
        else {
            seen.insert(anomaly(AnomalyKind::Stranded));
            continue;
        };
        if moving || resizing || scrolling {
            continue;
        }
        let Ok((display, dock)) = displays.get(strip_parent.parent()) else {
            continue;
        };
        let Ok(frame) = window.update_frame() else {
            continue;
        };
        if active {
            let expected = IRect::from_corners(*origin, *origin + *size);
            if (frame.min - expected.min).abs().max_element() > MISPLACED_POINTS {
                seen.insert(anomaly(AnomalyKind::Misplaced));
            }
        } else if in_view(frame, display.actual_display_bounds(dock, &config)) {
            seen.insert(anomaly(AnomalyKind::ParkedVisible));
        }
    }

    let entries = tracker.observe(unix_now(), &seen);
    if let Some(path) = journal_path()
        && let Err(err) = append(&path, &entries)
    {
        warn!("writing the journal: {err}");
    }
}

/// What `blink doctor` prints: the anomalies of the last `hours`, by kind, with
/// the apps they happened to most.
pub(crate) fn summarize(entries: &[Entry], now: u64, hours: u64) -> String {
    use std::fmt::Write as _;

    let since = now.saturating_sub(hours * 3600);
    let mut begun: HashMap<(AnomalyKind, WinID), u64> = HashMap::new();
    // Per kind: episodes, total seconds, longest, and episodes by app.
    let mut kinds: HashMap<AnomalyKind, (u32, u64, u64, HashMap<String, u32>)> = HashMap::new();
    for entry in entries.iter().filter(|entry| entry.at >= since) {
        match entry.phase {
            Phase::Begin => {
                begun.insert((entry.kind, entry.window), entry.at);
                let stats = kinds.entry(entry.kind).or_default();
                stats.0 += 1;
                let app = if entry.app.is_empty() {
                    "(unknown app)".to_string()
                } else {
                    entry.app.clone()
                };
                *stats.3.entry(app).or_default() += 1;
            }
            Phase::End => {
                if let Some(start) = begun.remove(&(entry.kind, entry.window)) {
                    let lasted = entry.at.saturating_sub(start);
                    let stats = kinds.entry(entry.kind).or_default();
                    stats.1 += lasted;
                    stats.2 = stats.2.max(lasted);
                }
            }
        }
    }

    let mut out = String::new();
    if kinds.is_empty() {
        let _ = writeln!(out, "No arrangement anomalies in the last {hours} h.");
        return out;
    }
    let _ = writeln!(out, "Arrangement anomalies in the last {hours} h:");
    let mut sorted = kinds.into_iter().collect::<Vec<_>>();
    sorted.sort_by_key(|(kind, _)| *kind);
    for (kind, (episodes, total, longest, by_app)) in sorted {
        let _ = writeln!(
            out,
            "\n  {} ({}): {episodes} time(s), {total} s in all, longest {longest} s",
            serde_json::to_string(&kind)
                .unwrap_or_default()
                .trim_matches('"'),
            kind.describe(),
        );
        let mut apps = by_app.into_iter().collect::<Vec<_>>();
        apps.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        for (app, count) in apps.into_iter().take(5) {
            let _ = writeln!(out, "    {count:>4}  {app}");
        }
    }
    let ongoing = begun.len();
    if ongoing > 0 {
        let _ = writeln!(out, "\n  {ongoing} still going on at the last check.");
    }
    out
}

/// Reads the journal (and its rotated predecessor) for `blink doctor`.
pub(crate) fn read_journal(path: &Path) -> Vec<Entry> {
    let rotated = path.with_extension("jsonl.1");
    [rotated.as_path(), path]
        .iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .flat_map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `blink doctor`: prints a summary of the journal's last `hours`.
pub(crate) fn doctor(hours: u64) {
    let Some(path) = journal_path() else {
        println!("No state directory to read the journal from.");
        return;
    };
    print!("{}", summarize(&read_journal(&path), unix_now(), hours));
    println!("\nJournal: {}", path.display());
}

#[cfg(test)]
mod tests {
    use super::{
        Anomaly, AnomalyKind, AnomalyTracker, Entry, Phase, append, read_journal, summarize,
    };
    use std::collections::HashSet;

    fn seen(anomalies: &[(AnomalyKind, i32)]) -> HashSet<Anomaly> {
        anomalies
            .iter()
            .map(|&(kind, window)| Anomaly {
                kind,
                window,
                app: "com.example.app".into(),
            })
            .collect()
    }

    #[test]
    fn a_blip_is_never_written_down() {
        let mut tracker = AnomalyTracker::default();
        assert_eq!(
            tracker.observe(0, &seen(&[(AnomalyKind::Misplaced, 1)])),
            Vec::<Entry>::new()
        );
        assert_eq!(tracker.observe(3, &seen(&[])), Vec::<Entry>::new());
    }

    #[test]
    fn a_lasting_anomaly_begins_and_ends() {
        let mut tracker = AnomalyTracker::default();
        let parked = [(AnomalyKind::ParkedVisible, 7)];
        assert_eq!(tracker.observe(0, &seen(&parked)), Vec::<Entry>::new());
        let begun = tracker.observe(3, &seen(&parked));
        assert_eq!(begun.len(), 1);
        assert_eq!(begun[0].phase, Phase::Begin);
        assert_eq!(
            tracker.observe(6, &seen(&parked)),
            Vec::<Entry>::new(),
            "once"
        );
        let ended = tracker.observe(9, &seen(&[]));
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].phase, Phase::End);
        assert_eq!(ended[0].at, 9);
    }

    #[test]
    fn doctor_sums_up_episodes_by_kind_and_app() {
        let entry = |at, phase, window, app: &str| Entry {
            at,
            kind: AnomalyKind::ParkedVisible,
            phase,
            window,
            app: app.into(),
        };
        let entries = [
            entry(1000, Phase::Begin, 1, "com.example.electron"),
            entry(1030, Phase::End, 1, "com.example.electron"),
            entry(2000, Phase::Begin, 2, "com.example.electron"),
            entry(2005, Phase::End, 2, "com.example.electron"),
            entry(2100, Phase::Begin, 3, "com.example.other"),
        ];
        let text = summarize(&entries, 3000, 1);
        assert!(text.contains("parked-visible"), "{text}");
        assert!(
            text.contains("3 time(s), 35 s in all, longest 30 s"),
            "{text}"
        );
        assert!(text.contains("   2  com.example.electron"), "{text}");
        assert!(text.contains("1 still going on"), "{text}");
        assert!(summarize(&entries, 100_000, 1).contains("No arrangement anomalies"));
    }

    #[test]
    fn journal_lines_round_trip() {
        let dir = std::env::temp_dir().join(format!("blink-journal-{}", std::process::id()));
        let path = dir.join("journal.jsonl");
        let _ = std::fs::remove_dir_all(&dir);
        let entry = Entry {
            at: 5,
            kind: AnomalyKind::Stranded,
            phase: Phase::Begin,
            window: 9,
            app: String::new(),
        };
        append(&path, std::slice::from_ref(&entry)).unwrap();
        append(&path, std::slice::from_ref(&entry)).unwrap();
        assert_eq!(read_journal(&path), vec![entry.clone(), entry]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
