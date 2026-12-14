//! Per-profile history of per-step timing errors.
//!
//! Each played stage appends one JSON line to `timing_history.jsonl` in the
//! profile's directory. The file is bounded by step count, oldest plays first.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use deadlib_log::warn;
use deadlib_os::calendar::CivilDateTime;
use deadlib_platform::atomic_write::write_atomic;
use deadsync_rules::timing::{ScatterFoot, ScatterPoint};
use deadsync_score::Grade;
use deadsync_score::stage_stats::{PlayerStageSummary, StageSummary};

use crate::{PlayerSide, player_side_index};

pub const TIMING_HISTORY_FILE_NAME: &str = "timing_history.jsonl";

/// Step entries kept across all lines; the newest play is kept regardless.
pub const TIMING_HISTORY_MAX_STEPS: usize = 10_000;

const STEPS_KEY: &str = "\"steps\":[";

/// One played stage, as written to a history line.
#[derive(Clone, Copy, Debug)]
pub struct TimingHistoryEntry<'a> {
    pub when: &'a str,
    pub title: &'a str,
    pub subtitle: &'a str,
    pub artist: &'a str,
    pub pack: &'a str,
    pub difficulty: &'a str,
    pub meter: u32,
    pub chart_hash: &'a str,
    pub music_rate: f32,
    pub bpm: [f64; 2],
    pub failed: bool,
    pub steps: &'a [ScatterPoint],
}

fn push_json_str(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

fn push_json_num(out: &mut String, value: f64, decimals: usize) {
    if value.is_finite() {
        let _ = write!(out, "{value:.decimals$}");
    } else {
        out.push_str("null");
    }
}

const fn foot_code(foot: ScatterFoot) -> u8 {
    match foot {
        ScatterFoot::Unknown => 0,
        ScatterFoot::Left => 1,
        ScatterFoot::Right => 2,
        ScatterFoot::Both => 3,
    }
}

/// Formats one history line, without a trailing newline. Each step is
/// `[beat,time_sec,offset_ms_or_null,direction_code,quantization_idx,foot,held_miss]`.
#[must_use]
pub fn timing_history_line(entry: &TimingHistoryEntry<'_>) -> String {
    let mut out = String::with_capacity(256 + entry.steps.len().saturating_mul(36));
    out.push_str("{\"v\":1,\"when\":");
    push_json_str(&mut out, entry.when);
    for (key, value) in [
        ("title", entry.title),
        ("subtitle", entry.subtitle),
        ("artist", entry.artist),
        ("pack", entry.pack),
        ("difficulty", entry.difficulty),
    ] {
        let _ = write!(out, ",\"{key}\":");
        push_json_str(&mut out, value);
    }
    let _ = write!(out, ",\"meter\":{},\"chart_hash\":", entry.meter);
    push_json_str(&mut out, entry.chart_hash);
    out.push_str(",\"music_rate\":");
    push_json_num(&mut out, f64::from(entry.music_rate), 3);
    out.push_str(",\"bpm\":[");
    push_json_num(&mut out, entry.bpm[0], 3);
    out.push(',');
    push_json_num(&mut out, entry.bpm[1], 3);
    let _ = write!(out, "],\"failed\":{},", entry.failed);
    out.push_str(STEPS_KEY);
    for (index, step) in entry.steps.iter().enumerate() {
        out.push_str(if index == 0 { "[" } else { ",[" });
        push_json_num(&mut out, f64::from(step.beat), 3);
        out.push(',');
        push_json_num(&mut out, f64::from(step.time_sec), 3);
        out.push(',');
        match step.offset_ms {
            Some(offset_ms) => push_json_num(&mut out, f64::from(offset_ms), 1),
            None => out.push_str("null"),
        }
        let _ = write!(
            out,
            ",{},{},{},{}]",
            step.direction_code,
            step.quantization_idx,
            foot_code(step.parity_foot),
            u8::from(step.miss_because_held),
        );
    }
    out.push_str("]}");
    out
}

/// Number of step entries in a history line. Quotes inside JSON strings are
/// escaped, so the last unescaped `"steps":[` is the real key, and every `[`
/// after it opens one step.
#[must_use]
pub fn timing_history_step_count(line: &str) -> usize {
    line.rfind(STEPS_KEY).map_or(0, |start| {
        line[start + STEPS_KEY.len()..]
            .bytes()
            .filter(|&byte| byte == b'[')
            .count()
    })
}

/// The new file contents after appending `new_line`: the oldest whole lines
/// are dropped until at most `max_steps` step entries remain, but the new
/// line is always kept.
#[must_use]
pub fn appended_timing_history(existing: &str, new_line: &str, max_steps: usize) -> String {
    let old_lines: Vec<&str> = existing
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let mut total = timing_history_step_count(new_line);
    let mut first_kept = old_lines.len();
    for (index, line) in old_lines.iter().enumerate().rev() {
        total = total.saturating_add(timing_history_step_count(line));
        if total > max_steps {
            break;
        }
        first_kept = index;
    }
    let kept = &old_lines[first_kept..];
    let mut out = String::with_capacity(
        kept.iter().map(|line| line.len() + 1).sum::<usize>() + new_line.len() + 1,
    );
    for line in kept {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(new_line);
    out.push('\n');
    out
}

fn append_timing_history(profile_dir: &Path, line: &str) -> std::io::Result<()> {
    // Serialize read-modify-write cycles from back-to-back stages.
    static WRITE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let path = profile_dir.join(TIMING_HISTORY_FILE_NAME);
    let existing = match std::fs::read(&path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let contents = appended_timing_history(&existing, line, TIMING_HISTORY_MAX_STEPS);
    write_atomic(&path, contents.as_bytes())
}

fn stage_timing_history_line(
    when: &str,
    stage: &StageSummary,
    player: &PlayerStageSummary,
) -> String {
    // The pack is the simfile's group folder: <pack>/<song>/<simfile>.
    let pack = stage
        .song
        .simfile_path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or("");
    timing_history_line(&TimingHistoryEntry {
        when,
        title: &stage.song.title,
        subtitle: &stage.song.subtitle,
        artist: &stage.song.artist,
        pack,
        difficulty: &player.chart.difficulty,
        meter: player.chart.meter,
        chart_hash: &player.chart.short_hash,
        music_rate: stage.music_rate,
        bpm: [player.chart.min_bpm, player.chart.max_bpm],
        failed: player.grade == Grade::Failed,
        steps: &player.scatter,
    })
}

/// Appends a played stage's per-step timing to each local profile's history.
///
/// Guests, autoplay and replay runs are skipped. The file is rewritten on a
/// short-lived thread so a slow disk cannot hold up the results screen; a
/// failure is only logged.
pub fn record_stage_timing_history(stage: &StageSummary) {
    let mut writes: Vec<(PathBuf, String)> = Vec::new();
    let mut when = None;
    for side in [PlayerSide::P1, PlayerSide::P2] {
        let Some(player) = &stage.players[player_side_index(side)] else {
            continue;
        };
        if player.disqualified || player.scatter.is_empty() {
            continue;
        }
        let Some(profile_id) = crate::runtime_active_local_profile_id_for_side(side) else {
            continue;
        };
        let when = when.get_or_insert_with(|| {
            let now = CivilDateTime::local_now();
            format!(
                "{}T{:02}:{:02}:{:02}",
                now.date(),
                now.hour(),
                now.minute(),
                now.second().min(59)
            )
        });
        writes.push((
            crate::app_runtime::local_profile_dir(&profile_id),
            stage_timing_history_line(when, stage, player),
        ));
    }
    if writes.is_empty() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("timing-history".to_owned())
        .spawn(move || {
            for (profile_dir, line) in writes {
                if let Err(error) = append_timing_history(&profile_dir, &line) {
                    warn!(
                        "Failed to record timing history in '{}': {error}",
                        profile_dir.display()
                    );
                }
            }
        });
    if let Err(error) = spawned {
        warn!("Failed to start the timing history writer: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(beat: f32, time_sec: f32, offset_ms: Option<f32>) -> ScatterPoint {
        ScatterPoint {
            time_sec,
            offset_ms,
            direction_code: 1,
            miss_because_held: false,
            row_index: 0,
            quantization_idx: 0,
            parity_foot: ScatterFoot::Unknown,
            beat,
        }
    }

    fn entry<'a>(title: &'a str, steps: &'a [ScatterPoint]) -> TimingHistoryEntry<'a> {
        TimingHistoryEntry {
            when: "2026-12-13T14:05:09",
            title,
            subtitle: "",
            artist: "Artist",
            pack: "Pack",
            difficulty: "Hard",
            meter: 9,
            chart_hash: "0123456789abcdef",
            music_rate: 1.0,
            bpm: [130.0, 130.0],
            failed: false,
            steps,
        }
    }

    fn line_with_steps(title: &str, count: usize) -> String {
        let steps = vec![step(1.0, 2.0, Some(3.0)); count];
        timing_history_line(&entry(title, &steps))
    }

    #[test]
    fn line_has_the_documented_format() {
        let steps = [
            step(10.25, 4.7308, Some(30.04)),
            ScatterPoint {
                direction_code: 5,
                quantization_idx: 3,
                parity_foot: ScatterFoot::Right,
                ..step(10.5, 4.84615, Some(-7.96))
            },
            ScatterPoint {
                miss_because_held: true,
                parity_foot: ScatterFoot::Both,
                ..step(11.0, 5.0769, None)
            },
        ];
        let line = timing_history_line(&TimingHistoryEntry {
            subtitle: "(Remix)",
            music_rate: 1.5,
            bpm: [65.0, 130.0],
            failed: true,
            ..entry("Song", &steps)
        });
        assert_eq!(
            line,
            concat!(
                r#"{"v":1,"when":"2026-12-13T14:05:09","title":"Song","subtitle":"(Remix)","#,
                r#""artist":"Artist","pack":"Pack","difficulty":"Hard","meter":9,"#,
                r#""chart_hash":"0123456789abcdef","music_rate":1.500,"bpm":[65.000,130.000],"#,
                r#""failed":true,"steps":[[10.250,4.731,30.0,1,0,0,0],"#,
                r#"[10.500,4.846,-8.0,5,3,2,0],[11.000,5.077,null,1,0,3,1]]}"#,
            )
        );
        assert_eq!(timing_history_step_count(&line), 3);
    }

    #[test]
    fn line_escapes_strings_and_writes_null_for_non_finite_numbers() {
        let steps = [step(f32::NAN, 1.0, Some(f32::INFINITY))];
        let line = timing_history_line(&entry("a\"b\\c\nd\u{1}é", &steps));
        assert!(line.contains(r#""title":"a\"b\\c\nd\u0001é","#));
        assert!(line.ends_with(r#""steps":[[null,1.000,null,1,0,0,0]]}"#));
        assert!(!line.contains('\n'));
    }

    #[test]
    fn step_count_ignores_brackets_and_keys_inside_strings() {
        let line = line_with_steps("[x] \"steps\":[[1],[2]", 4);
        assert_eq!(timing_history_step_count(&line), 4);
        assert_eq!(timing_history_step_count(&line_with_steps("Song", 0)), 0);
        assert_eq!(timing_history_step_count("not a history line"), 0);
    }

    #[test]
    fn append_keeps_everything_within_the_bound() {
        let existing = format!("{}\n{}\n", line_with_steps("a", 3), line_with_steps("b", 3));
        let new_line = line_with_steps("c", 4);
        let out = appended_timing_history(&existing, &new_line, 10);
        assert_eq!(out, format!("{existing}{new_line}\n"));
    }

    #[test]
    fn append_drops_the_oldest_whole_lines_over_the_bound() {
        let (a, b, c) = (
            line_with_steps("a", 3),
            line_with_steps("b", 3),
            line_with_steps("c", 3),
        );
        // A missing final newline and blank lines are tolerated.
        let existing = format!("{a}\n\n{b}\n{c}");
        let new_line = line_with_steps("d", 4);
        let out = appended_timing_history(&existing, &new_line, 9);
        assert_eq!(out, format!("{c}\n{new_line}\n"));
        // An older line is never kept past a dropped newer one.
        let existing = format!("{}\n{}\n", line_with_steps("small", 1), line_with_steps("big", 8));
        let out = appended_timing_history(&existing, &new_line, 9);
        assert_eq!(out, format!("{new_line}\n"));
    }

    #[test]
    fn append_never_drops_the_newest_line() {
        let existing = format!("{}\n", line_with_steps("a", 3));
        let new_line = line_with_steps("marathon", 25);
        let out = appended_timing_history(&existing, &new_line, 10);
        assert_eq!(out, format!("{new_line}\n"));
        assert_eq!(appended_timing_history("", &new_line, 0), format!("{new_line}\n"));
    }
}
