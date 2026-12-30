//! What a process can take over from the one before it when no source file has
//! changed: the compiled program of a script (`hot run`), and what a live
//! build reads from a project's sources.

use super::ExtractedHandlers;
use super::discover::{DiscoveredUnit, SourceText, SourceTexts};
use crate::hasher::{CacheKeyBuilder, CacheType};
use crate::lang::cache::bytecode_cache::{
    CachedBytecode, CachedBytecodeArtifacts, compress_payload, create_cache_metadata,
    decode_saved_program, encode_cached_bytecode,
};
use crate::lang::cache::latest::{Latest, LatestFile};
use ahash::AHashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Read every file of `units`, so that what is keyed by their contents and
/// what is parsed from them can't differ.
pub(super) fn read_units(units: &[DiscoveredUnit]) -> SourceTexts {
    use rayon::prelude::*;

    let files: Vec<&String> = units.iter().flat_map(|unit| &unit.files).collect();
    files
        .into_par_iter()
        .map(|file| {
            let text = SourceText::read(file).map_err(|error| error.to_string());
            (file.clone(), text)
        })
        .collect::<Vec<_>>()
        .into_iter()
        .collect()
}

/// The key of `units` as `texts` has them, in the order they load. `None` when
/// one of their files couldn't be read.
fn sources_key(units: &[DiscoveredUnit], texts: &SourceTexts) -> Option<CacheKeyBuilder> {
    let mut key = CacheKeyBuilder::new(CacheType::Bytecode);
    for unit in units {
        key = with_part(key, &unit.unit.id());
        key = with_part(key, &unit.unit.path().to_string_lossy());
        for file in &unit.files {
            let text = texts.get(file)?.as_ref().ok()?;
            key = with_part(with_part(key, file), &text.hash);
        }
        key = with_part(key, "");
    }
    Some(key)
}

fn with_part(key: CacheKeyBuilder, part: &str) -> CacheKeyBuilder {
    key.with_prefix(&part.len().to_string())
        .with_prefix(":")
        .with_prefix(part)
}

/// A run of a script whose compiled program may be saved, or be worth saving.
pub(super) struct SavedRun {
    file: LatestFile,
    key: String,
    /// The run before this one was of the same program.
    repeated: bool,
    /// An earlier run of this program looked up what it was compiled without.
    needs_all: bool,
}

/// What the file has in place of a program that a run found it had left too
/// much out of ([`SavedRun::note_needs_all`]).
const NEEDS_ALL: &[u8] = b"needs all of hot-std";

impl SavedRun {
    /// The run of `target`, a file `texts` has, with `units` loaded.
    ///
    /// The program is validated against the context variables that are set and
    /// the shortest schedule interval, so the key has both: a saved program
    /// is one that passed.
    pub(super) fn of(
        dir: PathBuf,
        target: &str,
        project_name: Option<&str>,
        units: &[DiscoveredUnit],
        texts: &SourceTexts,
        context: Option<&AHashMap<String, crate::val::Val>>,
        min_schedule_interval_secs: i64,
    ) -> Option<Self> {
        let place = std::fs::canonicalize(target).ok()?;
        let project_name = project_name.unwrap_or_default();
        let mut key = sources_key(units, texts)?;
        key = with_part(key, project_name);
        // As it was given: errors and `::meta/source` say it.
        key = with_part(key, target);
        key = with_part(key, &texts.get(target)?.as_ref().ok()?.hash);
        key = with_part(key, &min_schedule_interval_secs.to_string());
        let mut available: Vec<&String> = context.iter().flat_map(|keys| keys.keys()).collect();
        available.sort_unstable();
        for name in available {
            key = with_part(key, name);
        }
        Some(Self {
            file: LatestFile::new(dir, &[project_name, &place.to_string_lossy(), target]),
            key: key.finalize(),
            repeated: false,
            needs_all: false,
        })
    }

    /// The program, if an earlier run saved it.
    pub(super) fn find(&mut self) -> Option<Arc<CachedBytecode>> {
        match self.file.read(&self.key) {
            Latest::Nothing => None,
            Latest::Noted => {
                self.repeated = true;
                None
            }
            Latest::Answer(bytes) if bytes == NEEDS_ALL => {
                self.repeated = true;
                self.needs_all = true;
                None
            }
            Latest::Answer(bytes) => match decode_saved_program(&bytes, &self.key) {
                Ok(program) => Some(program),
                Err(error) => {
                    tracing::debug!("The saved program is not used: {error}");
                    self.file.remove();
                    None
                }
            },
        }
    }

    /// Whether to [`Self::save`] the program this run compiled. The first
    /// run of a program only notes it: one that is edited between runs never
    /// pays for saving what no run would use.
    pub(super) fn is_worth_saving(&self) -> bool {
        self.repeated
    }

    pub(super) fn note(&self) {
        self.file.note(&self.key);
    }

    /// Whether to compile this program with all of hot-std.
    pub(super) fn needs_all(&self) -> bool {
        self.needs_all
    }

    /// Record that this run had to compile what its program was compiled
    /// without. That takes longer than leaving it out saves, so the next run
    /// compiles, and saves, the program with all of hot-std.
    pub(super) fn note_needs_all(&self) {
        self.file.save(&self.key, NEEDS_ALL);
    }

    /// Save the program, and give it back as later runs will have it.
    pub(super) fn save(&self, artifacts: CachedBytecodeArtifacts) -> Arc<CachedBytecode> {
        let metadata = create_cache_metadata("", Vec::new(), self.key.clone());
        let program = Arc::new(CachedBytecode::new(metadata, artifacts));
        match encode_cached_bytecode(&program) {
            Ok(bytes) => self.file.save(&self.key, &bytes),
            Err(error) => tracing::debug!("The program is not saved: {error}"),
        }
        program
    }
}

/// What a live build reads from a project's sources, if it was read before.
pub(super) struct SavedExtraction {
    file: LatestFile,
    key: String,
}

impl SavedExtraction {
    pub(super) fn of(
        dir: PathBuf,
        project_name: &str,
        src_paths: &[String],
        units: &[DiscoveredUnit],
        texts: &SourceTexts,
    ) -> Option<Self> {
        let key = with_part(sources_key(units, texts)?, project_name).finalize();
        let places: Vec<String> = src_paths
            .iter()
            .filter_map(|path| std::fs::canonicalize(path).ok())
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        let mut parts = vec![project_name];
        parts.extend(places.iter().map(String::as_str));
        Some(Self {
            file: LatestFile::new(dir, &parts),
            key,
        })
    }

    pub(super) fn find(&self) -> Option<ExtractedHandlers> {
        let Latest::Answer(bytes) = self.file.read(&self.key) else {
            return None;
        };
        let decoded = decode_extraction(&bytes);
        if decoded.is_none() {
            self.file.remove();
        }
        decoded
    }

    pub(super) fn save(&self, extracted: &ExtractedHandlers) {
        // Meta can hold any value. What doesn't come back as it was is read
        // from the sources each time instead.
        if let Ok(bytes) = postcard::to_allocvec(extracted)
            && let Ok(bytes) = compress_payload(&bytes)
            && decode_extraction(&bytes).as_ref() == Some(extracted)
        {
            self.file.save(&self.key, &bytes);
        }
    }
}

fn decode_extraction(bytes: &[u8]) -> Option<ExtractedHandlers> {
    postcard::from_bytes(&zstd::decode_all(bytes).ok()?).ok()
}
