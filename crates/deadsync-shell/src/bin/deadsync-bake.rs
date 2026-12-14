//! Offline song-Lua baker: list, refresh, benchmark and compare stored bakes.
//!
//! A stored bake records only a hash of each compile-context field, so the
//! context is rebuilt from the song files and each player-dependent field is
//! recovered by hashing candidate values until the stored hash is matched.
//! Every recorded field must match before a bake is run; anything that does
//! not is reported and the entry is refused. Nothing is guessed.
//!
//! The tool runs against isolated data and cache directories and only writes
//! under `--scratch` and the cache directory it is told to refresh.
use deadsync_assets::song_lua::{compile_song_lua, compile_song_lua_layers};
use deadsync_chart::{ChartData, SongData};
use deadsync_gameplay::{
    GameplayConfig, GameplayInputPlayStyle as Style, GameplayInputPlayerSide as Side,
    GameplaySession, GameplayTurnOption, GameplayViewport,
};
use deadsync_shell::gameplay_entry::{PreparedGameplaySongLua, SONG_LUA_MEDIA_PROBES};
use deadsync_song_lua::bake_cache::tooling::{self, StoredBake};
use deadsync_song_lua::bake_cache::{BakeCache, BakeCacheStatus, prepare_song_lua_cached};
use deadsync_song_lua::{SongLuaCompileContext, SongLuaDifficulty, SongLuaSpeedMod};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

const USAGE: &str = "\
deadsync-bake: offline song-Lua baker

  deadsync-bake list   [--cache DIR]
  deadsync-bake rebake [--cache DIR] (--all | FILE...) [--out DIR] [--force]
  deadsync-bake bench  (FILE | --song DIR --difficulty NAME [player options]) [--repeat N]
  deadsync-bake check  [--cache DIR] (--all | FILE...)

Common options:
  --cache DIR      bake cache to read (default: ~/.cache/deadsync/song-lua-bake)
  --songs DIR      song root holding <group>/<song> folders; repeatable
                   (default: ~/.local/share/deadsync/songs)
  --ini FILE       deadsync.ini read (never written) for candidate machine
                   settings (default: ~/.local/share/deadsync/deadsync.ini)
  --game-dir DIR   directory holding the game's assets/, as the game's working
                   directory (default: this executable's directory)
  --scratch DIR    isolated data and cache directories for this run
                   (default: $TMPDIR/deadsync-bake-<pid>)
  -v               print the game's log lines

rebake writes into --out (default: the --cache directory itself). Entries whose
song files changed, or whose recorded inputs cannot all be reproduced, are
skipped with the reason.

bench --song options: --difficulty NAME, --style NAME (single), --speed X1.5|C650|M650,
  --mini PERCENT, --perspective NAME, --rate R, --noteskin NAME, --seed N.
bench --dump FILE writes the baked payload bytes of the last repeat to FILE.
check bakes and compares the payload byte-for-byte with the stored one. The
one field excluded is the payload's record of its own compile duration.
Each entry is baked in its own process. Verdicts: EQUAL; SAME CONTENT,
DIFFERENT ORDER (the same text lines in another order: some charts order
tracks by object identity, which follows what the process baked earlier, so
compare against entries made by one `rebake FILE` per process); DIFFERENT.
check --explain DIR writes both bakes as text into DIR when they differ.
";

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Preparation nests Lua composition deeply; match the game's load worker.
    let code = std::thread::Builder::new()
        .name("deadsync-bake".into())
        .stack_size(64 * 1024 * 1024)
        .spawn(move || {
            let code = match run(args) {
                Ok(code) => code,
                Err(error) => {
                    eprintln!("error: {error}");
                    2
                }
            };
            if let Some(scratch) = OWN_SCRATCH.lock().unwrap().take() {
                let _ = std::fs::remove_dir_all(scratch);
            }
            code
        })
        .expect("spawn bake worker")
        .join()
        .unwrap_or(3);
    std::process::ExitCode::from(code)
}

// ---------------------------------------------------------------------------
// Arguments

#[derive(Default)]
struct Args {
    command: String,
    cache: Option<PathBuf>,
    songs: Vec<PathBuf>,
    ini: Option<PathBuf>,
    game_dir: Option<PathBuf>,
    scratch: Option<PathBuf>,
    out: Option<PathBuf>,
    all: bool,
    force: bool,
    verbose: bool,
    repeat: usize,
    files: Vec<PathBuf>,
    song: Option<PathBuf>,
    dump: Option<PathBuf>,
    explain: Option<PathBuf>,
    options: HashMap<String, String>,
}

fn parse_args(raw: Vec<String>) -> Result<Args, String> {
    let mut args = Args {
        repeat: 1,
        ..Args::default()
    };
    let mut raw = raw.into_iter();
    args.command = raw.next().ok_or(USAGE)?;
    while let Some(arg) = raw.next() {
        let mut value = |name: &str| raw.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--cache" => args.cache = Some(value("--cache")?.into()),
            "--songs" => args.songs.push(value("--songs")?.into()),
            "--ini" => args.ini = Some(value("--ini")?.into()),
            "--game-dir" => args.game_dir = Some(value("--game-dir")?.into()),
            "--scratch" => args.scratch = Some(value("--scratch")?.into()),
            "--out" => args.out = Some(value("--out")?.into()),
            "--song" => args.song = Some(value("--song")?.into()),
            "--dump" => args.dump = Some(value("--dump")?.into()),
            "--explain" => args.explain = Some(value("--explain")?.into()),
            "--repeat" => {
                args.repeat = value("--repeat")?
                    .parse()
                    .map_err(|_| "--repeat needs a number")?;
            }
            "--all" => args.all = true,
            "--force" => args.force = true,
            "-v" => args.verbose = true,
            "-h" | "--help" => return Err(USAGE.to_owned()),
            "--difficulty" | "--style" | "--speed" | "--mini" | "--perspective" | "--rate"
            | "--noteskin" | "--seed" => {
                let name = arg.trim_start_matches('-').to_owned();
                args.options.insert(name, value(&arg)?);
            }
            other if other.starts_with('-') => return Err(format!("unknown option {other}")),
            _ => args.files.push(arg.into()),
        }
    }
    // The tool later enters the game directory; keep paths meaning what the
    // caller wrote.
    let absolute = |path: &mut PathBuf| {
        if let Ok(full) = std::path::absolute(&*path) {
            *path = full;
        }
    };
    for path in [
        &mut args.cache,
        &mut args.ini,
        &mut args.game_dir,
        &mut args.scratch,
        &mut args.out,
        &mut args.song,
        &mut args.dump,
        &mut args.explain,
    ]
    .into_iter()
    .flatten()
    {
        absolute(path);
    }
    args.songs.iter_mut().for_each(absolute);
    args.files.iter_mut().for_each(absolute);
    Ok(args)
}

/// The scratch directory, when this run chose it rather than the caller.
static OWN_SCRATCH: Mutex<Option<PathBuf>> = Mutex::new(None);

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from)
}

// ---------------------------------------------------------------------------
// Logging: forward to stderr when asked, and keep the compile-timing lines.

struct CaptureLog {
    verbose: bool,
    timings: Mutex<Vec<String>>,
}

static LOG: CaptureLog = CaptureLog {
    verbose: false,
    timings: Mutex::new(Vec::new()),
};
static VERBOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl deadlib_log::Log for CaptureLog {
    fn enabled(&self, level: deadlib_log::Level, _target: &str) -> bool {
        level <= deadlib_log::Level::Info
    }

    fn log(&self, record: deadlib_log::Record<'_>) {
        if record.level > deadlib_log::Level::Info {
            return;
        }
        let text = record.args.to_string();
        if text.starts_with("Song lua compile timing:") {
            self.timings.lock().unwrap().push(text.clone());
        }
        let verbose = self.verbose || VERBOSE.load(std::sync::atomic::Ordering::Relaxed);
        if verbose || record.level <= deadlib_log::Level::Warn {
            eprintln!("  [{:?} {}] {text}", record.level, record.target);
        }
    }

    fn flush(&self) {}
}

/// Stage timings (ms) of the compiles logged since the last call, summed
/// across a song's entries. Compiles under one second are not logged.
fn take_stage_timings() -> Vec<(String, f64)> {
    let lines = std::mem::take(&mut *LOG.timings.lock().unwrap());
    let mut stages: Vec<(String, f64)> = Vec::new();
    for line in lines {
        let Some(rest) = line.split("' elapsed_ms=").nth(1) else {
            continue;
        };
        for pair in rest.split(' ').skip(1) {
            let Some((name, value)) = pair.split_once("_ms=") else {
                continue;
            };
            let Ok(value) = value.parse::<f64>() else {
                continue;
            };
            match stages.iter_mut().find(|(known, _)| known == name) {
                Some((_, total)) => *total += value,
                None => stages.push((name.to_owned(), value)),
            }
        }
    }
    stages
}

// ---------------------------------------------------------------------------
// Environment

struct Environment {
    game_dir: PathBuf,
    ini: HashMap<String, String>,
    song_roots: Vec<PathBuf>,
    /// Cache subdirectory name -> song folder, for every song under the roots.
    songs_by_key: HashMap<String, PathBuf>,
    probe_cache: BakeCache,
}

fn read_ini(path: &Path) -> HashMap<String, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect()
}

fn environment(args: &Args, services: bool) -> Result<Environment, String> {
    let game_dir = match &args.game_dir {
        Some(dir) => dir.clone(),
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .ok_or("cannot find this executable's directory; pass --game-dir")?,
    };
    if services {
        if !game_dir.join("assets/noteskins").is_dir() {
            return Err(format!(
                "{} has no assets/noteskins; pass --game-dir",
                game_dir.display()
            ));
        }
        let scratch = args.scratch.clone().unwrap_or_else(|| {
            let scratch =
                std::env::temp_dir().join(format!("deadsync-bake-{}", std::process::id()));
            // A directory this run made up is removed when the run ends.
            *OWN_SCRATCH.lock().unwrap() = Some(scratch.clone());
            scratch
        });
        // The game resolves assets against its working directory first.
        std::env::set_current_dir(&game_dir)
            .map_err(|error| format!("cannot enter {}: {error}", game_dir.display()))?;
        let dirs = deadsync_config::dirs::AppDirs {
            cache_dir: scratch.join("cache"),
            data_dir: scratch.join("data"),
            exe_dir: game_dir.clone(),
            portable: false,
        };
        dirs.ensure_dirs_exist();
        deadsync_shell::app::init_paths(&dirs).map_err(str::to_owned)?;
    }
    let ini_path = args
        .ini
        .clone()
        .unwrap_or_else(|| home().join(".local/share/deadsync/deadsync.ini"));
    let song_roots = if args.songs.is_empty() {
        vec![home().join(".local/share/deadsync/songs")]
    } else {
        args.songs.clone()
    };
    let probe_cache = BakeCache::new("/nonexistent", deadsync_assets::song_lua::SONG_LUA_BAKE_HOST_BUILD);
    let mut songs_by_key = HashMap::new();
    // Songs sit one to three folders below a root (packs may nest).
    let mut pending: Vec<(PathBuf, usize)> = song_roots.iter().map(|root| (root.clone(), 0)).collect();
    while let Some((directory, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if depth >= 1 {
                let key = probe_cache
                    .song_entries_directory(&path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                songs_by_key.insert(key, path.clone());
            }
            if depth < 2 {
                pending.push((path, depth + 1));
            }
        }
    }
    Ok(Environment {
        game_dir,
        ini: read_ini(&ini_path),
        song_roots,
        songs_by_key,
        probe_cache,
    })
}

fn cache_dir(args: &Args) -> PathBuf {
    args.cache
        .clone()
        .unwrap_or_else(|| home().join(".cache/deadsync/song-lua-bake"))
}

fn entry_files(args: &Args) -> Result<Vec<PathBuf>, String> {
    if !args.all {
        if args.files.is_empty() {
            return Err("name bake files, or pass --all".to_owned());
        }
        return Ok(args.files.clone());
    }
    let cache = cache_dir(args);
    let mut files = Vec::new();
    let songs = std::fs::read_dir(&cache)
        .map_err(|error| format!("cannot list {}: {error}", cache.display()))?;
    for song in songs.filter_map(Result::ok) {
        let Ok(entries) = std::fs::read_dir(song.path()) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "bake") {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn song_dir_of(environment: &Environment, file: &Path) -> Option<PathBuf> {
    let key = file.parent()?.file_name()?.to_string_lossy().into_owned();
    environment.songs_by_key.get(&key).cloned()
}

// ---------------------------------------------------------------------------
// Candidate values for hashed fields

const DIFFICULTIES: [SongLuaDifficulty; 6] = [
    SongLuaDifficulty::Beginner,
    SongLuaDifficulty::Easy,
    SongLuaDifficulty::Medium,
    SongLuaDifficulty::Hard,
    SongLuaDifficulty::Challenge,
    SongLuaDifficulty::Edit,
];

const STYLES: [(Style, &str); 10] = [
    (Style::Single, "single"),
    (Style::Versus, "versus"),
    (Style::Double, "double"),
    (Style::PumpSingle, "pump-single"),
    (Style::PumpVersus, "pump-versus"),
    (Style::PumpDouble, "pump-double"),
    (Style::Couple, "couple"),
    (Style::Routine, "routine"),
    (Style::PumpCouple, "pump-couple"),
    (Style::PumpRoutine, "pump-routine"),
];

const TURNS: [GameplayTurnOption; 9] = [
    GameplayTurnOption::None,
    GameplayTurnOption::Mirror,
    GameplayTurnOption::LRMirror,
    GameplayTurnOption::UDMirror,
    GameplayTurnOption::Left,
    GameplayTurnOption::Right,
    GameplayTurnOption::Shuffle,
    GameplayTurnOption::Blender,
    GameplayTurnOption::Random,
];

const PERSPECTIVES: [(deadsync_profile::Perspective, &str); 5] = [
    (deadsync_profile::Perspective::Overhead, "Overhead"),
    (deadsync_profile::Perspective::Hallway, "Hallway"),
    (deadsync_profile::Perspective::Distant, "Distant"),
    (deadsync_profile::Perspective::Incoming, "Incoming"),
    (deadsync_profile::Perspective::Space, "Space"),
];

fn perspective_effects(
    perspective: deadsync_profile::Perspective,
) -> deadsync_gameplay::PerspectiveEffects {
    let (tilt, skew) = perspective.tilt_skew();
    deadsync_gameplay::PerspectiveEffects { tilt, skew }
}

/// Decimal values as the game would have parsed or computed them.
fn decimals(from: i32, to: i32, scale: i32) -> impl Iterator<Item = f32> {
    (from..=to).flat_map(move |step| {
        let digits = match scale {
            1 => 0,
            10 => 1,
            100 => 2,
            _ => 3,
        };
        let parsed: f32 = format!("{:.*}", digits, f64::from(step) / f64::from(scale))
            .parse()
            .unwrap_or(0.0);
        [parsed, step as f32 / scale as f32, step as f32 * (1.0 / scale as f32)]
    })
}

fn speedmods() -> impl Iterator<Item = SongLuaSpeedMod> {
    decimals(1, 2000, 100)
        .map(SongLuaSpeedMod::X)
        .chain(decimals(1, 4000, 1).flat_map(|value| {
            [
                SongLuaSpeedMod::C(value),
                SongLuaSpeedMod::M(value),
                SongLuaSpeedMod::A(value),
            ]
        }))
}

fn scroll_effects() -> impl Iterator<Item = (deadsync_gameplay::ScrollEffects, String)> {
    (0u8..32).map(|bits| {
        let flag = |bit: u8| bits & (1 << bit) != 0;
        let mut names = Vec::new();
        for (bit, name) in ["Reverse", "Split", "Alternate", "Cross", "Centered"]
            .iter()
            .enumerate()
        {
            if flag(bit as u8) {
                names.push(*name);
            }
        }
        (
            deadsync_gameplay::scroll_effects_from_flags(
                flag(0),
                flag(1),
                flag(2),
                flag(3),
                flag(4),
            ),
            if names.is_empty() {
                "Standard".to_owned()
            } else {
                names.join("+")
            },
        )
    })
}

fn noteskin_names(game_dir: &Path) -> Vec<String> {
    let mut names = vec![deadsync_profile::NoteSkin::default().to_string()];
    let mut pending = vec![(game_dir.join("assets/noteskins"), 0)];
    while let Some((directory, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            if entry.path().is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                names.push(name.to_ascii_lowercase());
                names.push(name);
                if depth < 3 {
                    pending.push((entry.path(), depth + 1));
                }
            }
        }
    }
    names
}

/// Replace `current` with the candidate whose hash is the stored one.
fn solve<T: std::fmt::Debug>(
    stored: Option<&u64>,
    current: &mut T,
    candidates: impl IntoIterator<Item = T>,
) -> bool {
    let Some(stored) = stored else {
        // Not recorded by the build that wrote the entry; the final
        // comparison of every recorded name decides.
        return true;
    };
    if tooling::value_hash(current) == *stored {
        return true;
    }
    for candidate in candidates {
        if tooling::value_hash(&candidate) == *stored {
            *current = candidate;
            return true;
        }
    }
    false
}

fn find<T: std::fmt::Debug>(stored: Option<&u64>, candidates: impl IntoIterator<Item = T>) -> Option<T> {
    let stored = stored?;
    candidates
        .into_iter()
        .find(|candidate| tooling::value_hash(candidate) == *stored)
}

/// A short description of the recorded player inputs, recovered from hashes.
fn describe(inputs: &[(String, u64)], game_dir: &Path) -> String {
    let stored: HashMap<&str, u64> = inputs
        .iter()
        .map(|(name, value)| (name.as_str(), *value))
        .collect();
    let unknown = || "?".to_owned();
    let style = find(stored.get("style_name"), STYLES.iter().map(|(_, name)| (*name).to_owned()))
        .unwrap_or_else(unknown);
    let rate = find(stored.get("song_music_rate"), decimals(5, 400, 100))
        .map_or_else(unknown, |rate| format!("{rate}"));
    let skins = noteskin_names(game_dir);
    let mut text = format!("{style} rate={rate}");
    for player in ["p1", "p2"] {
        let key = |field: &str| format!("{player}.{field}");
        if find(stored.get(key("enabled").as_str()), [true]).is_none() {
            continue;
        }
        let difficulty = find(stored.get(key("difficulty").as_str()), DIFFICULTIES)
            .map_or_else(unknown, |value| format!("{value:?}"));
        let speed = find(stored.get(key("speedmod").as_str()), speedmods()).map_or_else(
            unknown,
            |value| match value {
                SongLuaSpeedMod::X(value) => format!("{value}x"),
                SongLuaSpeedMod::C(value) => format!("C{value}"),
                SongLuaSpeedMod::M(value) => format!("M{value}"),
                SongLuaSpeedMod::A(value) => format!("A{value}"),
            },
        );
        let mini = find(
            stored.get(key("mini").as_str()),
            (-400..=400).map(|percent| percent as f32 / 100.0),
        )
        .map_or_else(unknown, |value| format!("{:.0}%", value * 100.0));
        let perspective = PERSPECTIVES
            .iter()
            .find(|(perspective, _)| {
                stored.get(key("perspective").as_str())
                    == Some(&tooling::value_hash(&perspective_effects(*perspective)))
            })
            .map_or_else(unknown, |(_, name)| (*name).to_owned());
        let scroll = scroll_effects()
            .find(|(effects, _)| {
                stored.get(key("scroll").as_str()) == Some(&tooling::value_hash(effects))
            })
            .map_or_else(unknown, |(_, name)| name);
        let turn = find(stored.get(key("turn_option").as_str()), TURNS)
            .map_or_else(unknown, |value| format!("{value:?}"));
        let skin = find(stored.get(key("noteskin_name").as_str()), skins.iter().cloned())
            .unwrap_or_else(unknown);
        text.push_str(&format!(
            " | {player}: {difficulty} {speed} mini={mini} {perspective} scroll={scroll} turn={turn} skin={skin}"
        ));
    }
    let observed: Vec<&str> = inputs
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| tooling::is_observed_input(name))
        .collect();
    if !observed.is_empty() {
        text.push_str(&format!(" | observed: {}", observed.join(",")));
    }
    text
}

// ---------------------------------------------------------------------------
// Rebuilding a compile context

struct Session {
    song: Arc<SongData>,
    context: SongLuaCompileContext,
    /// Song-derived inputs whose recorded hash another build wrote in a
    /// form this build does not reproduce. Empty for this build's entries.
    unverified: Vec<String>,
}

/// Inputs computed from the song files alone (given the machine offsets,
/// which are verified separately through `global_offset_seconds` and
/// `song_note_bounds`). Their hashes are of `Debug` text, so a build that
/// changed a type's fields records a different hash for the same value.
/// When an entry comes from another build and the song folder is unchanged,
/// these may be rebuilt from the files without matching the old hash: the
/// new bake is stored under this build's hashes, so the game accepts it only
/// if its own session produces the same values.
const SONG_DERIVED: [&str; 18] = [
    "song_timing",
    "player_timing",
    "song_step_timing",
    "song_step_notes",
    "song_step_row_beats",
    "song_steps",
    "song_step_chart_indices",
    "song_timing_bpms",
    "song_display_bpms",
    "background_sources",
    "background_activations",
    "background_media_activations",
    "background_upper_left_colors",
    "layer_start_beats",
    "foreground_names",
    "song.background_changes",
    "song.background_layer2_changes",
    "music_length_seconds",
];

/// The inputs that pick a session; everything else is either derived from
/// the song files or patched into the context afterwards.
#[derive(Clone)]
struct Machine {
    global_offset: f32,
    pad_stick: f32,
    pack_ini_offsets: bool,
    sync_pref: deadsync_chart::SyncPref,
    center_1player: bool,
    viewport: (f32, f32),
    display: (u32, u32),
    aspect: f32,
    renderer: String,
    rate: f32,
    autoplay: f32,
    seed: u32,
}

fn find_simfile(song_dir: &Path) -> Result<PathBuf, String> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(song_dir)
        .map_err(|error| format!("cannot list {}: {error}", song_dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| {
                    extension.eq_ignore_ascii_case("ssc") || extension.eq_ignore_ascii_case("sm")
                })
        })
        .collect();
    // The game prefers the .ssc of a folder that has both.
    found.sort_by_key(|path| {
        (
            !path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("ssc")),
            path.clone(),
        )
    });
    found
        .into_iter()
        .next()
        .ok_or_else(|| format!("{} has no simfile", song_dir.display()))
}

fn song_config(offset: f32) -> deadsync_simfile::runtime::RuntimeSongConfig {
    // Nothing is cached: the isolated cache directory starts empty.
    deadsync_simfile::runtime::RuntimeSongConfig::new(false, false, offset)
}

fn build_context(
    song: &Arc<SongData>,
    chart_indices: [usize; 2],
    style: Style,
    side: Side,
    machine: &Machine,
) -> Result<SongLuaCompileContext, String> {
    let players = style.player_count();
    let session = GameplaySession {
        play_style: style,
        player_side: side,
        joined_sides: if players == 2 {
            [true, true]
        } else {
            [side == Side::P1, side == Side::P2]
        },
        ..Default::default()
    };
    let config = GameplayConfig {
        global_offset_seconds: machine.global_offset,
        pad_stick_seconds: machine.pad_stick,
        machine_pack_ini_offsets: machine.pack_ini_offsets,
        machine_default_sync_pref: machine.sync_pref,
        center_1player_notefield: machine.center_1player,
        ..Default::default()
    };
    let payloads = deadsync_simfile::app_runtime::load_gameplay_charts(
        song,
        &chart_indices,
        song_config(machine.global_offset),
        |_| true,
    )?;
    let charts: [Arc<ChartData>; 2] =
        std::array::from_fn(|player| Arc::new(song.charts[chart_indices[player]].clone()));
    let profiles: [deadsync_profile::Profile; 2] =
        std::array::from_fn(|_| deadsync_profile::Profile::default());
    let scroll = profiles.each_ref().map(|profile| profile.scroll_speed);
    let viewport = GameplayViewport::new(machine.viewport.0, machine.viewport.1);
    deadsync_shell::gameplay_entry::song_lua_context(
        SONG_LUA_MEDIA_PROBES,
        song,
        &charts,
        std::array::from_fn(|player| &payloads[player.min(payloads.len() - 1)].timing),
        &profiles,
        &scroll,
        machine.rate,
        viewport,
        machine.display,
        machine.aspect,
        machine.autoplay,
        &session,
        &config,
        &machine.renderer,
        machine.seed,
        false,
    )
}

fn ini_f32(environment: &Environment, key: &str) -> Option<f32> {
    environment.ini.get(key)?.parse().ok()
}

fn apply_metrics(context: &SongLuaCompileContext) {
    use deadlib_present::space;
    space::set_current_metrics(space::Metrics::centered(
        context.screen_width,
        context.screen_height,
    ));
    space::set_current_window_px(context.display_width as u32, context.display_height as u32);
}

/// Rebuild the session a stored entry was baked for. Every recorded input
/// that is not an observation made while the scripts ran must reproduce.
fn reconstruct(
    environment: &Environment,
    stored_inputs: &[(String, u64)],
    song_dir: &Path,
    other_build: bool,
) -> Result<Session, String> {
    let stored: HashMap<&str, u64> = stored_inputs
        .iter()
        .map(|(name, value)| (name.as_str(), *value))
        .collect();
    if let Some((name, _)) = stored_inputs
        .iter()
        .find(|(name, _)| name.starts_with("supplied."))
    {
        return Err(format!(
            "the entry records the host-supplied input {name}, which this tool cannot reproduce"
        ));
    }
    let need = |name: &str| -> Result<String, String> {
        Err(format!("cannot reproduce the recorded {name}"))
    };

    // Machine settings, seeded from the ini and confirmed by hash.
    let ini = |key: &str| ini_f32(environment, key);
    let Some(global_offset) = find(
        stored.get("global_offset_seconds"),
        ini("globaloffsetseconds")
            .into_iter()
            .chain(decimals(-500, 500, 1000)),
    ) else {
        return need("global_offset_seconds").map(|_| unreachable!());
    };
    let Some(pad_stick) = find(
        stored.get("pad_stick_seconds"),
        ini("padstickseconds")
            .into_iter()
            .chain(decimals(0, 1000, 1000)),
    ) else {
        return need("pad_stick_seconds").map(|_| unreachable!());
    };
    let Some(rate) = find(stored.get("song_music_rate"), decimals(5, 400, 100)) else {
        return need("song_music_rate").map(|_| unreachable!());
    };
    let aspects = [4.0 / 3.0, 16.0 / 9.0, 16.0 / 10.0, 5.0 / 4.0, 21.0 / 9.0, 1.0];
    let Some(aspect) = find(
        stored.get("display_aspect_ratio"),
        ini("displayaspectratio").into_iter().chain(aspects),
    ) else {
        return need("display_aspect_ratio").map(|_| unreachable!());
    };
    let heights = [480.0f32, 720.0, 1080.0];
    let widths: Vec<f32> = aspects
        .iter()
        .chain(ini("displayaspectratio").iter())
        .flat_map(|aspect| {
            heights
                .iter()
                .flat_map(move |height| [height * aspect, (height * aspect).round(), (height * aspect).ceil(), (height * aspect).floor()])
        })
        .chain([854.0, 640.0])
        .collect();
    let (Some(screen_width), Some(screen_height)) = (
        find(stored.get("screen_width"), widths.iter().copied()),
        find(stored.get("screen_height"), heights),
    ) else {
        return need("screen_width/screen_height").map(|_| unreachable!());
    };
    let pixels = |key: &str, common: &[u32]| -> Vec<f32> {
        ini(key)
            .into_iter()
            .chain(common.iter().map(|value| *value as f32))
            .chain((1..=8192).map(|value| value as f32))
            .collect()
    };
    let (Some(display_width), Some(display_height)) = (
        find(stored.get("display_width"), pixels("displaywidth", &[1920, 1440, 1280, 640])),
        find(stored.get("display_height"), pixels("displayheight", &[1080, 720, 480])),
    ) else {
        return need("display_width/display_height").map(|_| unreachable!());
    };
    let renderer_names: Vec<String> = environment
        .ini
        .get("videorenderer")
        .cloned()
        .into_iter()
        .chain(
            ["Vulkan", "OpenGL", "Software", "Metal", "DirectX", "null", "vulkan", "opengl", "software", "metal"]
                .map(str::to_owned),
        )
        .collect();
    let Some(renderer) = renderer_names.iter().find(|name| {
        let text = if name.eq_ignore_ascii_case("null") {
            (*name).clone()
        } else {
            format!("opengl,{name}")
        };
        stored.get("video_renderers") == Some(&tooling::value_hash(&text))
    }) else {
        return need("video_renderers").map(|_| unreachable!());
    };
    let Some(style_name) = find(
        stored.get("style_name"),
        STYLES.iter().map(|(_, name)| (*name).to_owned()),
    ) else {
        return need("style_name").map(|_| unreachable!());
    };
    let style = STYLES
        .iter()
        .find(|(_, name)| *name == style_name)
        .map(|(style, _)| *style)
        .expect("style listed");
    let autoplay = find(stored.get("p1.autoplay"), [0.0f32, 1.0]).unwrap_or(0.0);

    let simfile = find_simfile(song_dir)?;
    let song = Arc::new(deadsync_simfile::app_runtime::parse_song_for_test(
        &simfile,
        global_offset,
    )?);
    if song.background_lua_changes.is_empty() && song.foreground_lua_changes.is_empty() {
        return Err("the song no longer declares Lua layers".to_owned());
    }

    // Charts: every chart of the style whose difficulty hashes as recorded.
    let chart_candidates = |player: &str| -> Vec<usize> {
        let key = format!("{player}.difficulty");
        song.charts
            .iter()
            .enumerate()
            .filter(|(_, chart)| chart.chart_type.eq_ignore_ascii_case(style.chart_type()))
            .filter(|(_, chart)| {
                let difficulty = DIFFICULTIES.iter().find(|difficulty| {
                    difficulty
                        .sm_name()
                        .eq_ignore_ascii_case(&format!("Difficulty_{}", chart.difficulty))
                        || format!("{difficulty:?}").eq_ignore_ascii_case(&chart.difficulty)
                });
                // The game's own mapping decides; this only narrows the search.
                difficulty.is_none_or(|difficulty| {
                    stored.get(key.as_str()) == Some(&tooling::value_hash(difficulty))
                })
            })
            .map(|(index, _)| index)
            .collect()
    };
    let first = chart_candidates("p1");
    let second = if style.player_count() == 2 {
        chart_candidates("p2")
    } else {
        vec![usize::MAX]
    };
    if first.is_empty() || second.is_empty() {
        return Err(format!(
            "the song has no {} chart with the recorded difficulty",
            style.chart_type()
        ));
    }

    let mut machine = Machine {
        global_offset,
        pad_stick,
        pack_ini_offsets: false,
        sync_pref: deadsync_chart::SyncPref::Null,
        center_1player: false,
        viewport: (screen_width, screen_height),
        display: (display_width as u32, display_height as u32),
        aspect,
        renderer: renderer.clone(),
        rate,
        autoplay,
        seed: 1,
    };
    let sync_settings = [
        (false, deadsync_chart::SyncPref::Null),
        (true, deadsync_chart::SyncPref::Null),
        (true, deadsync_chart::SyncPref::Itg),
    ];
    let mut closest: Option<(usize, Vec<String>, SongLuaCompileContext)> = None;
    for &p1_chart in &first {
        for &p2_chart in &second {
            for side in [Side::P1, Side::P2] {
                for (pack_ini_offsets, sync_pref) in sync_settings {
                    machine.pack_ini_offsets = pack_ini_offsets;
                    machine.sync_pref = sync_pref;
                    let indices = [p1_chart, if p2_chart == usize::MAX { p1_chart } else { p2_chart }];
                    let mut context = build_context(&song, indices, style, side, &machine)?;
                    patch_players(environment, &stored, &song, style, &mut context);
                    let unmatched = unmatched_inputs(&song, &context, stored_inputs);
                    if unmatched.is_empty() {
                        return Ok(Session {
                            song,
                            context,
                            unverified: Vec::new(),
                        });
                    }
                    if closest
                        .as_ref()
                        .is_none_or(|(count, _, _)| unmatched.len() < *count)
                    {
                        closest = Some((unmatched.len(), unmatched, context));
                    }
                }
            }
        }
    }
    let Some((_, names, context)) = closest else {
        return Err("no session could be built for the song".to_owned());
    };
    if other_build && names.iter().all(|name| SONG_DERIVED.contains(&name.as_str())) {
        return Ok(Session {
            song,
            context,
            unverified: names,
        });
    }
    Err(format!(
        "cannot reproduce the recorded inputs: {} (song files, machine settings or the chart loader changed in a way this tool cannot follow)",
        names.join(", ")
    ))
}

/// Names of recorded pre-bake inputs whose value this context does not have.
fn unmatched_inputs(
    song: &SongData,
    context: &SongLuaCompileContext,
    stored_inputs: &[(String, u64)],
) -> Vec<String> {
    let current: HashMap<String, u64> = tooling::session_input_hashes(song, context, &[])
        .into_iter()
        .collect();
    stored_inputs
        .iter()
        .filter(|(name, _)| !tooling::is_observed_input(name) && name != "calendar.month")
        .filter(|(name, value)| current.get(name) != Some(value))
        .map(|(name, _)| name.clone())
        .collect()
}

/// Recover the profile-dependent fields from their recorded hashes.
fn patch_players(
    environment: &Environment,
    stored: &HashMap<&str, u64>,
    song: &SongData,
    style: Style,
    context: &mut SongLuaCompileContext,
) {
    let width = context.screen_width;
    let center = width * 0.5;
    let side_positions = |offsets: bool| -> Vec<f32> {
        let mut positions = vec![center];
        for p2 in [false, true] {
            let base = deadsync_gameplay::gameplay_side_field_center_x(width, center, p2);
            let sign = if p2 { 1.0 } else { -1.0 };
            let range = if offsets { 0..=50 } else { 0..=0 };
            for offset in range {
                positions.push(base + sign * offset as f32);
            }
        }
        positions
    };
    let positions = side_positions(true);
    if let Some(stored) = stored.get("versus_player_screen_x") {
        let p1: Vec<f32> = positions.iter().copied().collect();
        'search: for left in &p1 {
            for right in &p1 {
                let candidate = Some([*left, *right]);
                if tooling::value_hash(&candidate) == *stored {
                    context.versus_player_screen_x = candidate;
                    break 'search;
                }
            }
        }
    }
    let judgment_textures: Vec<Option<PathBuf>> = std::iter::once(None)
        .chain(
            deadsync_assets::textures::judgment_texture_choices()
                .iter()
                .filter_map(|choice| {
                    let path = deadsync_assets::textures::texture_key_source_path(
                        &choice.key,
                        &choice.key,
                        deadsync_assets::resolve_asset_path,
                    );
                    std::fs::canonicalize(path).ok().map(Some)
                }),
        )
        .collect();
    let skins = noteskin_names(&environment.game_dir);
    let turn_seed = deadsync_gameplay::turn_seed_for_song(song);
    for (index, player) in context.players.iter_mut().enumerate() {
        let name = |field: &str| format!("p{}.{field}", index + 1);
        let get = |field: &str| stored.get(name(field).as_str());
        solve(get("autoplay"), &mut player.autoplay, [0.0, 1.0]);
        solve(get("speedmod"), &mut player.speedmod, speedmods());
        solve(
            get("mini"),
            &mut player.mini,
            (-400..=400).map(|percent| percent as f32 / 100.0),
        );
        solve(
            get("scroll"),
            &mut player.scroll,
            scroll_effects().map(|(effects, _)| effects),
        );
        solve(
            get("perspective"),
            &mut player.perspective,
            PERSPECTIVES
                .iter()
                .map(|(perspective, _)| perspective_effects(*perspective)),
        );
        if solve(get("turn_option"), &mut player.turn_option, TURNS) {
            player.column_take_from = deadsync_gameplay::turn_column_mapping(
                player.turn_option,
                style.cols_per_player(),
                turn_seed,
            );
        }
        solve(get("noteskin_name"), &mut player.noteskin_name, skins.iter().cloned());
        solve(
            get("judgment_texture"),
            &mut player.judgment_texture,
            judgment_textures.iter().cloned(),
        );
        solve(get("column_cues"), &mut player.column_cues, [false, true]);
        solve(
            get("background_filter_percent"),
            &mut player.background_filter_percent,
            0..=u8::MAX,
        );
        solve(get("hide_lifebar"), &mut player.hide_lifebar, [false, true]);
        solve(get("hide_danger"), &mut player.hide_danger, [false, true]);
        solve(
            get("life_meter_type"),
            &mut player.life_meter_type,
            [
                deadsync_profile::LifeMeterType::Standard,
                deadsync_profile::LifeMeterType::Surround,
                deadsync_profile::LifeMeterType::Vertical,
            ]
            .map(|kind| kind.to_string()),
        );
        solve(get("nps_graph_at_top"), &mut player.nps_graph_at_top, [false, true]);
        solve(
            get("step_statistics_enabled"),
            &mut player.step_statistics_enabled,
            [false, true],
        );
        solve(
            get("timing_windows"),
            &mut player.timing_windows,
            (0u8..32).map(|bits| std::array::from_fn(|window| bits & (1 << window) != 0)),
        );
        solve(get("screen_x"), &mut player.screen_x, positions.iter().copied());
    }
}

// ---------------------------------------------------------------------------
// Baking

type Prepared = PreparedGameplaySongLua;

/// CPU seconds this process has used; wall time is unreliable on a busy
/// machine. Zero where /proc is unavailable.
fn cpu_seconds() -> f64 {
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return 0.0;
    };
    // Fields after the parenthesized command name; utime and stime are the
    // 12th and 13th of those, in clock ticks (100 per second on Linux).
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return 0.0;
    };
    let mut fields = rest.split_ascii_whitespace().skip(11);
    let ticks: f64 = fields
        .next()
        .into_iter()
        .chain(fields.next())
        .filter_map(|field| field.parse::<f64>().ok())
        .sum();
    ticks / 100.0
}

struct BakeRun {
    prepared: Prepared,
    seconds: f64,
    cpu_seconds: f64,
    stages: Vec<(String, f64)>,
    volatile: Option<&'static str>,
}

fn bake(session: &Session) -> BakeRun {
    apply_metrics(&session.context);
    let _ = take_stage_timings();
    let started = Instant::now();
    let cpu_started = cpu_seconds();
    let (prepared, reads) = deadsync_song_lua::bake_inputs::record(|| {
        deadsync_song_lua::playback::prepare_song_lua_with_runtime_fallback(
            &session.song,
            &session.context,
            compile_song_lua,
            compile_song_lua_layers,
        )
    });
    BakeRun {
        prepared,
        seconds: started.elapsed().as_secs_f64(),
        cpu_seconds: cpu_seconds() - cpu_started,
        stages: take_stage_timings(),
        volatile: reads.volatile,
    }
}

/// Observed inputs (clock reads, external scripts) whose value has moved on.
fn observed_changes(stored: &StoredBake) -> Vec<String> {
    stored
        .inputs
        .iter()
        .filter(|(name, _)| tooling::is_observed_input(name))
        .filter(|(name, value)| tooling::observed_input_now(name) != Some(*value))
        .map(|(name, _)| name.clone())
        .collect()
}

fn calendar_changed(stored: &StoredBake) -> bool {
    let month = deadsync_song_lua::song_lua_local_date_globals().month_of_year as i64 as u64;
    stored
        .inputs
        .iter()
        .any(|(name, value)| name == "calendar.month" && *value != month)
}

fn age(path: &Path) -> String {
    let seconds = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .map_or(0, |age| age.as_secs());
    match seconds {
        0..=5_399 => format!("{}m", seconds / 60),
        5_400..=172_799 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

fn song_label(environment: &Environment, song_dir: &Path) -> String {
    environment
        .song_roots
        .iter()
        .find_map(|root| song_dir.strip_prefix(root).ok())
        .unwrap_or(song_dir)
        .display()
        .to_string()
}

/// Open and locate one stored entry, or say why it is skipped.
fn open_entry(
    environment: &Environment,
    file: &Path,
) -> Result<(StoredBake, PathBuf), String> {
    let stored = tooling::read_stored_bake(file).map_err(|error| error.to_string())?;
    if stored.format != tooling::CURRENT_FORMAT {
        return Err(format!(
            "format {} entry: it does not list its song files, so it cannot be checked against the folder",
            stored.format
        ));
    }
    let song_dir = song_dir_of(environment, file)
        .ok_or("its song folder is not under the song roots (missing or moved); pass --songs")?;
    if let Some(change) = stored.song_files_change(&song_dir) {
        return Err(format!("{}: {change}", song_label(environment, &song_dir)));
    }
    Ok((stored, song_dir))
}

fn note_unverified(session: &Session) {
    if !session.unverified.is_empty() {
        println!(
            "    note: written by another build; rebuilt from the unchanged song files without matching its hash of: {}",
            session.unverified.join(", ")
        );
    }
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    if values.is_empty() {
        return 0.0;
    }
    let middle = values.len() / 2;
    if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) * 0.5
    }
}

// ---------------------------------------------------------------------------
// Commands

fn run(raw: Vec<String>) -> Result<u8, String> {
    let args = parse_args(raw)?;
    VERBOSE.store(args.verbose, std::sync::atomic::Ordering::Relaxed);
    let _ = deadlib_log::set_logger(&LOG);
    deadlib_log::set_max_level(deadlib_log::LevelFilter::Info);
    match args.command.as_str() {
        "list" => list(&args),
        "rebake" => rebake(&args),
        "bench" => bench(&args),
        "check" => check(&args),
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(0)
        }
        other => Err(format!("unknown command {other}\n{USAGE}")),
    }
}

fn list(args: &Args) -> Result<u8, String> {
    let mut all = Args {
        all: true,
        ..Args::default()
    };
    all.cache.clone_from(&args.cache);
    let environment = environment(args, false)?;
    let current = environment.probe_cache.build_identities();
    for file in entry_files(&all)? {
        let stored = match tooling::read_stored_bake(&file) {
            Ok(stored) => stored,
            Err(error) => {
                println!("{}\n    unreadable: {error}", file.display());
                continue;
            }
        };
        let song_dir = song_dir_of(&environment, &file);
        let song = song_dir.as_deref().map_or_else(
            || "(song folder not found under the song roots)".to_owned(),
            |dir| song_label(&environment, dir),
        );
        let build = match stored.builds {
            Some(builds) if builds == current => "current build".to_owned(),
            Some(builds) => format!(
                "other build ({}{})",
                if builds[0] == current[0] { "" } else { "baker " },
                if builds[1] == current[1] { "" } else { "host" },
            )
            .replace(" )", ")"),
            None => "other build (format 1)".to_owned(),
        };
        let files = match (&song_dir, stored.format == tooling::CURRENT_FORMAT) {
            (Some(dir), true) => match stored.song_files_change(dir) {
                None => "song files unchanged".to_owned(),
                Some(change) => change,
            },
            (Some(_), false) => "song files not recorded".to_owned(),
            (None, _) => "song missing".to_owned(),
        };
        println!("{}", file.display());
        println!("    song:   {song}");
        println!("    inputs: {}", describe(&stored.inputs, &environment.game_dir));
        println!(
            "    {} KiB packed, {} KiB baked, {} old, format {}, {build}, {files}",
            stored.packed_bytes / 1024,
            stored.decoded_bytes / 1024,
            age(&file),
            stored.format,
        );
    }
    Ok(0)
}

fn rebake(args: &Args) -> Result<u8, String> {
    let files = entry_files(args)?;
    let environment = environment(args, true)?;
    let out = args.out.clone().unwrap_or_else(|| cache_dir(args));
    let cache = BakeCache::new(&out, deadsync_assets::song_lua::SONG_LUA_BAKE_HOST_BUILD);
    let current = cache.build_identities();
    // Headers first: storing a bake drops the song's outdated entries, as it
    // does in the game, and those may be entries still waiting to be redone.
    let entries: Vec<(PathBuf, Result<(StoredBake, PathBuf), String>)> = files
        .into_iter()
        .map(|file| {
            let entry = open_entry(&environment, &file);
            (file, entry)
        })
        .collect();
    let (mut done, mut skipped) = (0, 0);
    for (file, entry) in entries {
        println!("{}", file.display());
        let (stored, song_dir) = match entry {
            Ok(entry) => entry,
            Err(reason) => {
                println!("    skipped: {reason}");
                skipped += 1;
                continue;
            }
        };
        if stored.builds == Some(current) && !args.force && args.out.is_none() {
            println!("    already baked by this build");
            continue;
        }
        let changed = observed_changes(&stored);
        if changed.iter().any(|name| name.starts_with("file.")) {
            println!("    skipped: a script outside the song folder changed: {}", changed.join(", "));
            skipped += 1;
            continue;
        }
        let session = match reconstruct(
            &environment,
            &stored.inputs,
            &song_dir,
            stored.builds != Some(current),
        ) {
            Ok(session) => session,
            Err(reason) => {
                println!("    skipped: {reason}");
                skipped += 1;
                continue;
            }
        };
        note_unverified(&session);
        if !changed.is_empty() || calendar_changed(&stored) {
            println!(
                "    note: the stored bake read the clock ({}); the new bake reads today's values, as the game would",
                if changed.is_empty() { "calendar.month".to_owned() } else { changed.join(", ") },
            );
        }
        apply_metrics(&session.context);
        let _ = take_stage_timings();
        let started = Instant::now();
        let (_, status): (Prepared, BakeCacheStatus) = prepare_song_lua_cached(
            &cache,
            &session.song,
            &session.context,
            &[],
            compile_song_lua,
            compile_song_lua_layers,
        );
        let seconds = started.elapsed().as_secs_f64();
        match status {
            BakeCacheStatus::Stored => {
                println!("    rebaked '{}' in {seconds:.1} s", session.song.title);
                done += 1;
            }
            BakeCacheStatus::Hit => println!("    already baked by this build"),
            BakeCacheStatus::NotStored(reason) => {
                println!("    baked in {seconds:.1} s but not stored: {reason}");
                skipped += 1;
            }
            BakeCacheStatus::Bypassed => {
                println!("    skipped: the cache does not apply to this song");
                skipped += 1;
            }
        }
    }
    println!("rebaked {done}, skipped {skipped}; output in {}", out.display());
    Ok(u8::from(skipped > 0))
}

fn session_from_options(args: &Args, environment: &Environment) -> Result<Session, String> {
    let song_dir = args.song.as_ref().ok_or("bench needs FILE or --song DIR")?;
    let option = |name: &str| args.options.get(name).map(String::as_str);
    let style_name = option("style").unwrap_or("single");
    let style = STYLES
        .iter()
        .find(|(_, name)| *name == style_name)
        .map(|(style, _)| *style)
        .ok_or_else(|| format!("unknown style {style_name}"))?;
    let ini = |key: &str| ini_f32(environment, key);
    let aspect = ini("displayaspectratio").unwrap_or(16.0 / 9.0);
    let machine = Machine {
        global_offset: ini("globaloffsetseconds").unwrap_or(0.0),
        pad_stick: ini("padstickseconds").unwrap_or(0.0),
        pack_ini_offsets: false,
        sync_pref: deadsync_chart::SyncPref::Null,
        center_1player: false,
        viewport: (480.0 * aspect, 480.0),
        display: (
            ini("displaywidth").unwrap_or(1280.0) as u32,
            ini("displayheight").unwrap_or(720.0) as u32,
        ),
        aspect,
        renderer: environment
            .ini
            .get("videorenderer")
            .cloned()
            .unwrap_or_else(|| "Vulkan".to_owned()),
        rate: option("rate").map_or(Ok(1.0), str::parse).map_err(|_| "bad --rate")?,
        autoplay: 0.0,
        seed: option("seed").map_or(Ok(1), str::parse).map_err(|_| "bad --seed")?,
    };
    let simfile = find_simfile(song_dir)?;
    let song = Arc::new(deadsync_simfile::app_runtime::parse_song_for_test(
        &simfile,
        machine.global_offset,
    )?);
    let wanted = option("difficulty").unwrap_or("Challenge");
    let chart = song
        .charts
        .iter()
        .position(|chart| {
            chart.chart_type.eq_ignore_ascii_case(style.chart_type())
                && chart.difficulty.eq_ignore_ascii_case(wanted)
        })
        .ok_or_else(|| {
            format!(
                "no {} {wanted} chart; the song has: {}",
                style.chart_type(),
                song.charts
                    .iter()
                    .map(|chart| format!("{} {}", chart.chart_type, chart.difficulty))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;
    let mut context = build_context(&song, [chart, chart], style, Side::P1, &machine)?;
    let player = &mut context.players[0];
    if let Some(speed) = option("speed") {
        let (kind, value) = if let Some(value) = speed.strip_suffix(['x', 'X']) {
            ('X', value)
        } else {
            speed.split_at(1).0.chars().next().map_or(('?', ""), |kind| (kind, &speed[1..]))
        };
        let value: f32 = value.parse().map_err(|_| "bad --speed")?;
        player.speedmod = match kind.to_ascii_uppercase() {
            'X' => SongLuaSpeedMod::X(value),
            'C' => SongLuaSpeedMod::C(value),
            'M' => SongLuaSpeedMod::M(value),
            'A' => SongLuaSpeedMod::A(value),
            _ => return Err("bad --speed".to_owned()),
        };
    }
    if let Some(mini) = option("mini") {
        player.mini = mini.parse::<f32>().map_err(|_| "bad --mini")? / 100.0;
    }
    if let Some(name) = option("perspective") {
        let (perspective, _) = PERSPECTIVES
            .iter()
            .find(|(_, known)| known.eq_ignore_ascii_case(name))
            .ok_or("bad --perspective")?;
        player.perspective = perspective_effects(*perspective);
    }
    if let Some(name) = option("noteskin") {
        player.noteskin_name = name.to_owned();
    }
    Ok(Session {
        song,
        context,
        unverified: Vec::new(),
    })
}

fn bench(args: &Args) -> Result<u8, String> {
    let environment = environment(args, true)?;
    let session = if let Some(file) = args.files.first() {
        let stored = tooling::read_stored_bake(file).map_err(|error| error.to_string())?;
        let song_dir = song_dir_of(&environment, file)
            .ok_or("its song folder is not under the song roots; pass --songs")?;
        if let Some(change) = stored.song_files_change(&song_dir) {
            println!("note: song files changed since the stored bake: {change}");
        }
        println!("song:   {}", song_label(&environment, &song_dir));
        println!("inputs: {}", describe(&stored.inputs, &environment.game_dir));
        let other_build = stored.builds != Some(environment.probe_cache.build_identities());
        let session = reconstruct(&environment, &stored.inputs, &song_dir, other_build)?;
        note_unverified(&session);
        session
    } else {
        session_from_options(args, &environment)?
    };
    // The baker samples every frame up to the end of the music.
    let bounds = session.context.song_note_bounds.unwrap_or([0.0, -1.0]);
    println!(
        "sampled: {:.1} s of music at rate {}; notes span {:.1} s to {:.1} s ({:.1} s after the last note)",
        session.context.music_length_seconds,
        session.context.song_music_rate,
        bounds[0],
        bounds[1],
        (session.context.music_length_seconds - bounds[1]).max(0.0),
    );
    let mut totals = Vec::new();
    let mut cpu_totals = Vec::new();
    let mut stages: BTreeMap<usize, (String, Vec<f64>)> = BTreeMap::new();
    let mut last = None;
    for repeat in 0..args.repeat.max(1) {
        let run = bake(&session);
        println!(
            "run {}: {:.3} s wall, {:.2} s cpu{}",
            repeat + 1,
            run.seconds,
            run.cpu_seconds,
            run.volatile
                .map_or_else(String::new, |reason| format!(" (not storable: {reason})")),
        );
        totals.push(run.seconds * 1000.0);
        cpu_totals.push(run.cpu_seconds * 1000.0);
        for (index, (name, value)) in run.stages.iter().enumerate() {
            stages
                .entry(index)
                .or_insert_with(|| (name.clone(), Vec::new()))
                .1
                .push(*value);
        }
        last = Some(run);
    }
    println!("{:<22} {:>12} {:>12}", "phase", "min ms", "median ms");
    for (name, values) in stages.values_mut() {
        let min = values.iter().copied().fold(f64::INFINITY, f64::min);
        println!("{name:<22} {min:>12.1} {:>12.1}", median(values));
    }
    if stages.is_empty() {
        println!("(no phase breakdown: compiles under one second are not timed)");
    }
    let min = totals.iter().copied().fold(f64::INFINITY, f64::min);
    println!("{:<22} {min:>12.1} {:>12.1}", "total (wall)", median(&mut totals));
    let min = cpu_totals.iter().copied().fold(f64::INFINITY, f64::min);
    println!("{:<22} {min:>12.1} {:>12.1}", "total (cpu)", median(&mut cpu_totals));
    if let (Some(path), Some(mut run)) = (&args.dump, last) {
        let bytes = tooling::comparable_payload_bytes(&mut run.prepared)?;
        std::fs::write(path, &bytes).map_err(|error| error.to_string())?;
        println!("payload: {} bytes written to {}", bytes.len(), path.display());
    }
    Ok(0)
}

/// Set in the per-entry processes `check` starts.
const CHECK_CHILD: &str = "DEADSYNC_BAKE_CHECK_CHILD";

/// A bake's entry order can depend on what the process baked before, so
/// each entry is compared in a process that has baked nothing else.
fn check_each_in_its_own_process(args: &Args, files: &[PathBuf]) -> Result<u8, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let (mut equal, mut reordered, mut different, mut skipped) = (0, 0, 0, 0);
    for file in files {
        let mut command = std::process::Command::new(&exe);
        command.arg("check").arg(file).env(CHECK_CHILD, "1");
        for (flag, value) in [
            ("--ini", &args.ini),
            ("--game-dir", &args.game_dir),
            ("--scratch", &args.scratch),
            ("--explain", &args.explain),
        ] {
            if let Some(value) = value {
                command.arg(flag).arg(value);
            }
        }
        for root in &args.songs {
            command.arg("--songs").arg(root);
        }
        if args.verbose {
            command.arg("-v");
        }
        let status = command
            .status()
            .map_err(|error| format!("cannot start {}: {error}", exe.display()))?;
        match status.code() {
            Some(0) => equal += 1,
            Some(10) => reordered += 1,
            Some(11) => skipped += 1,
            _ => different += 1,
        }
    }
    println!(
        "equal {equal}, same content in another order {reordered}, different {different}, skipped {skipped}"
    );
    Ok(u8::from(different > 0 || skipped > 0))
}

fn check(args: &Args) -> Result<u8, String> {
    let files = entry_files(args)?;
    let child = std::env::var_os(CHECK_CHILD).is_some();
    if files.len() > 1 && !child {
        return check_each_in_its_own_process(args, &files);
    }
    let environment = environment(args, true)?;
    let current = environment.probe_cache.build_identities();
    let (mut equal, mut different, mut skipped) = (0, 0, 0);
    let mut reordered_count = 0;
    for file in files {
        println!("{}", file.display());
        let (stored, song_dir) = match open_entry(&environment, &file) {
            Ok(entry) => entry,
            Err(reason) => {
                println!("    skipped: {reason}");
                skipped += 1;
                continue;
            }
        };
        let session = match reconstruct(
            &environment,
            &stored.inputs,
            &song_dir,
            stored.builds != Some(current),
        ) {
            Ok(session) => session,
            Err(reason) => {
                println!("    skipped: {reason}");
                skipped += 1;
                continue;
            }
        };
        note_unverified(&session);
        let expected = match stored.payload(&file) {
            Ok(bytes) => bytes,
            Err(reason) => {
                println!("    skipped: {reason}");
                skipped += 1;
                continue;
            }
        };
        // The payload carries its own compile duration; compare without it.
        let mut stored_bake = None;
        let expected = match tooling::decode_payload(&expected).and_then(|mut stored: Prepared| {
            let bytes = tooling::comparable_payload_bytes(&mut stored)?;
            stored_bake = Some(stored);
            Ok(bytes)
        }) {
            Ok(bytes) => bytes,
            Err(reason) => {
                println!("    skipped: the stored payload does not decode with this build: {reason}");
                skipped += 1;
                continue;
            }
        };
        let mut run = bake(&session);
        let actual = tooling::comparable_payload_bytes(&mut run.prepared)?;
        let mut notes = Vec::new();
        if stored.builds != Some(current) {
            notes.push("stored by another build".to_owned());
        }
        let changed = observed_changes(&stored);
        if !changed.is_empty() || calendar_changed(&stored) {
            notes.push(format!("clock inputs moved on: {}", changed.join(",")));
        }
        if let Some(reason) = run.volatile {
            notes.push(format!("not reproducible: {reason}"));
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!(" [{}]", notes.join("; "))
        };
        if actual == expected {
            println!(
                "    EQUAL: {} bytes, baked in {:.1} s ({:.1} s cpu){notes}",
                actual.len(),
                run.seconds,
                run.cpu_seconds
            );
            equal += 1;
        } else {
            let first = actual
                .iter()
                .zip(&expected)
                .position(|(new, old)| new != old)
                .unwrap_or_else(|| actual.len().min(expected.len()));
            // Some charts bake the same tracks and message writes in an
            // order that follows object identity, which differs with what
            // the process baked before. Tell that apart from new content.
            let stored_text = stored_bake.map(|stored| format!("{stored:#?}")).unwrap_or_default();
            let new_text = format!("{:#?}", run.prepared);
            let sorted = |text: &str| {
                let mut lines: Vec<&str> = text.lines().collect();
                lines.sort_unstable();
                lines.join("\n")
            };
            let reordered = actual.len() == expected.len() && sorted(&stored_text) == sorted(&new_text);
            if reordered {
                println!(
                    "    SAME CONTENT, DIFFERENT ORDER: {} bytes, first difference at byte {first}, baked in {:.1} s ({:.1} s cpu){notes}",
                    actual.len(),
                    run.seconds,
                    run.cpu_seconds,
                );
                reordered_count += 1;
            } else {
                println!(
                    "    DIFFERENT: stored {} bytes, new {} bytes, first difference at byte {first}, baked in {:.1} s ({:.1} s cpu){notes}",
                    expected.len(),
                    actual.len(),
                    run.seconds,
                    run.cpu_seconds,
                );
                different += 1;
            }
            if let Some(directory) = &args.explain {
                let name = file
                    .file_stem()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let _ = std::fs::create_dir_all(directory);
                let old = directory.join(format!("{name}.stored.txt"));
                let new = directory.join(format!("{name}.new.txt"));
                let written = std::fs::write(&old, stored_text)
                    .and_then(|()| std::fs::write(&new, new_text));
                match written {
                    Ok(()) => println!("    compare {} with {}", old.display(), new.display()),
                    Err(error) => println!("    cannot write the explanation: {error}"),
                }
            }
        }
    }
    if child {
        return Ok(match (different, reordered_count, skipped) {
            (0, 0, 0) => 0,
            (0, _, 0) => 10,
            (0, _, _) => 11,
            _ => 12,
        });
    }
    println!(
        "equal {equal}, same content in another order {reordered_count}, different {different}, skipped {skipped}"
    );
    Ok(u8::from(different > 0 || skipped > 0))
}
