//! Read-only access to stored bakes for offline tools (`deadsync-bake`).
//!
//! Nothing here is used by the game. It exposes the pieces a tool needs to
//! list entries, tell whether one still applies, and compare a fresh bake
//! with a stored one, without widening what the cache itself accepts.
use super::{
    BUILD, BakeCache, BakeInput, EXTERNAL_FILE, FORMAT, FixedInputs, HOST_ANSWER, Header, MAGIC,
    MAX_INPUT_NAME_BYTES, MAX_INPUTS, bytes_hash, debug_hash, fixed_change, folder_files,
    observed_input, session_inputs, text_hash,
};
use crate::SongLuaCompileContext;
use crate::playback::PreparedGameplaySongLua;
use bincode::Encode;
use deadsync_chart::SongData;
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

/// The header of one stored entry.
#[derive(Debug, Clone)]
pub struct StoredBake {
    pub format: u32,
    /// The baker's build identity, then the host's. `None` for format 1,
    /// which kept only a combined hash of builds and song files.
    pub builds: Option<[u64; 2]>,
    /// Song folder listing at bake time. `None` for format 1.
    pub files: Option<Vec<BakeInput>>,
    /// Every recorded input: name and hash of its value.
    pub inputs: Vec<BakeInput>,
    pub decoded_bytes: u64,
    pub packed_bytes: u64,
    decoded_hash: u64,
    payload_offset: u64,
}

/// The format this build writes and accepts.
pub const CURRENT_FORMAT: u32 = FORMAT;

/// Read an entry's header. Format 1 entries (a 16-byte combined key in
/// place of the build identities and file list) are read for listing only.
pub fn read_stored_bake(path: &Path) -> io::Result<StoredBake> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut prefix = [0u8; 18];
    reader.read_exact(&mut prefix)?;
    if &prefix[..14] != MAGIC {
        return Err(super::invalid("not a bake cache entry"));
    }
    let format = u32::from_le_bytes([prefix[14], prefix[15], prefix[16], prefix[17]]);
    if format == FORMAT {
        let mut reader = Counted {
            reader: BufReader::new(File::open(path)?),
            read: 0,
        };
        let header = Header::read(&mut reader)?;
        return Ok(StoredBake {
            format,
            builds: Some(header.fixed.builds),
            files: Some(header.fixed.files),
            inputs: header.inputs,
            decoded_bytes: header.decoded_bytes,
            packed_bytes: header.packed_bytes,
            decoded_hash: header.decoded_hash,
            payload_offset: reader.read,
        });
    }
    if format != 1 {
        return Err(super::invalid("unsupported bake cache format"));
    }
    let mut word = [0u8; 8];
    let u32_of = |reader: &mut BufReader<File>| -> io::Result<u32> {
        let mut bytes = [0u8; 4];
        reader.read_exact(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    };
    let mut key = [0u8; 16];
    reader.read_exact(&mut key)?;
    let count = u32_of(&mut reader)?;
    if count > MAX_INPUTS {
        return Err(super::invalid("too many recorded inputs"));
    }
    let mut inputs = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let length = u32_of(&mut reader)? as usize;
        if length > MAX_INPUT_NAME_BYTES {
            return Err(super::invalid("recorded input name is too long"));
        }
        let mut name = vec![0; length];
        reader.read_exact(&mut name)?;
        let name =
            String::from_utf8(name).map_err(|_| super::invalid("input name is not UTF-8"))?;
        reader.read_exact(&mut word)?;
        inputs.push((name, u64::from_le_bytes(word)));
    }
    let mut sizes = [0u64; 3];
    for size in &mut sizes {
        reader.read_exact(&mut word)?;
        *size = u64::from_le_bytes(word);
    }
    Ok(StoredBake {
        format,
        builds: None,
        files: None,
        inputs,
        decoded_bytes: sizes[0],
        packed_bytes: sizes[1],
        decoded_hash: sizes[2],
        payload_offset: 0,
    })
}

struct Counted<R> {
    reader: R,
    read: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.read += count as u64;
        Ok(count)
    }
}

impl StoredBake {
    /// The decompressed, verified payload bytes of a current-format entry.
    pub fn payload(&self, path: &Path) -> Result<Vec<u8>, String> {
        if self.format != FORMAT {
            return Err(format!("format {} payloads are not readable", self.format));
        }
        let mut bytes = std::fs::read(path).map_err(|error| error.to_string())?;
        let start = self.payload_offset as usize;
        let end = start + self.packed_bytes as usize;
        if bytes.len() < end {
            return Err("bake cache entry is truncated".to_owned());
        }
        bytes.truncate(end);
        let decoded = zstd::bulk::decompress(&bytes[start..], self.decoded_bytes as usize)
            .map_err(|error| error.to_string())?;
        if decoded.len() as u64 != self.decoded_bytes || bytes_hash(&decoded) != self.decoded_hash
        {
            return Err("bake cache payload is damaged".to_owned());
        }
        Ok(decoded)
    }

    /// Why the song folder no longer matches this entry, if it does not.
    /// `None` also for format 1, which cannot tell.
    #[must_use]
    pub fn song_files_change(&self, song_dir: &Path) -> Option<String> {
        let files = self.files.as_ref()?;
        let mut current = Vec::new();
        folder_files(song_dir, song_dir, 0, &mut current);
        if *files == current {
            return None;
        }
        let builds = [0, 0];
        Some(fixed_change(
            &FixedInputs {
                builds,
                files: files.clone(),
            },
            &FixedInputs {
                builds,
                files: current,
            },
        ))
    }
}

impl BakeCache {
    /// This build's identities as an entry records them: baker, then host.
    #[must_use]
    pub fn build_identities(&self) -> [u64; 2] {
        [text_hash(BUILD), text_hash(&self.host_build)]
    }

    /// The directory holding a song's entries.
    #[must_use]
    pub fn song_entries_directory(&self, song_dir: &Path) -> std::path::PathBuf {
        self.song_directory(song_dir)
    }
}

/// The payload bytes [`super::store`] would write for this bake.
pub fn payload_bytes<S: Encode>(prepared: &PreparedGameplaySongLua<S>) -> Result<Vec<u8>, String> {
    bincode::encode_to_vec(prepared, bincode::config::standard())
        .map_err(|error| format!("the bake cannot be persisted: {error}"))
}

/// Decode payload bytes into a bake, as the cache does on a hit.
pub fn decode_payload<S>(payload: &[u8]) -> Result<PreparedGameplaySongLua<S>, String>
where
    S: bincode::Decode<()> + 'static,
{
    match bincode::decode_from_slice::<PreparedGameplaySongLua<S>, _>(
        payload,
        bincode::config::standard(),
    ) {
        Ok((prepared, consumed)) if consumed == payload.len() => Ok(prepared),
        Ok(_) => Err("bake cache payload has trailing data".to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// Payload bytes for comparing two bakes of the same session. A payload
/// carries the wall-clock duration of its own compile, which differs on
/// every run and decides nothing during play; it is zeroed here.
pub fn comparable_payload_bytes<S: Encode>(
    prepared: &mut PreparedGameplaySongLua<S>,
) -> Result<Vec<u8>, String> {
    if let Some(primary) = &mut prepared.primary {
        primary.compile_ms = 0.0;
    }
    payload_bytes(prepared)
}

/// The hash an entry records for a context field with this value.
pub fn value_hash(value: &impl fmt::Debug) -> u64 {
    debug_hash(value)
}

/// Every input the cache would record for this session before baking.
#[must_use]
pub fn session_input_hashes(
    song: &SongData,
    context: &SongLuaCompileContext,
    host_inputs: &[BakeInput],
) -> Vec<BakeInput> {
    session_inputs(song, context, host_inputs)
}

/// Whether an input was recorded while the scripts ran (a host answer or an
/// external script) rather than taken from the compile context.
#[must_use]
pub fn is_observed_input(name: &str) -> bool {
    name.starts_with(HOST_ANSWER) || name.starts_with(EXTERNAL_FILE)
}

/// The value an observed input has right now.
#[must_use]
pub fn observed_input_now(name: &str) -> Option<u64> {
    observed_input(name)
}
