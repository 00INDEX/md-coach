//! Project-local deck research. Metadata is the atomic commit record.
//!
//! Construct this store with the application's `runtime/cache/decks` directory.
//! It never discovers or writes Codex's global memories. Only a controller that
//! has received a successful final model response may call `save`; streaming,
//! cancelled, failed and unfinished responses must never be passed to it.

use super::deck::*;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const CACHE_SCHEMA: u32 = 1;
pub(super) const MAX_MARKDOWN_BYTES: usize = 2 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 32 * 1024;
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMetadata {
    pub schema_version: u32,
    pub deck_hash: String,
    pub card_text_hash: String,
    pub prompt_version: String,
    pub prompt_hash: String,
    pub cache_key: String,
    pub completion_status: String,
    pub model_label: String,
    pub created_at_unix_ms: u64,
    pub markdown_file: String,
    pub markdown_sha256: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct CachedMemory {
    pub markdown: String,
    pub metadata: CacheMetadata,
    pub markdown_path: PathBuf,
}

/// Only a genuine cache miss permits learning; storage failures remain errors.
#[derive(Clone, Debug)]
pub enum CacheDecision {
    Reuse(Box<CachedMemory>),
    Learn,
}

#[derive(Clone, Debug)]
pub struct CacheStore {
    root: PathBuf,
}

impl CacheStore {
    /// The caller supplies a project-owned cache root, not a global memory path.
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn decide(&self, context: &DeckContext) -> Result<CacheDecision> {
        match self.load(context)? {
            Some(memory) => Ok(CacheDecision::Reuse(Box::new(memory))),
            None => Ok(CacheDecision::Learn),
        }
    }

    /// A missing, interrupted, corrupt, stale or explicitly unfinished entry is
    /// a miss. Filesystem access failures are errors rather than invented hits.
    pub fn load(&self, context: &DeckContext) -> Result<Option<CachedMemory>> {
        let directory = self.directory(context)?;
        let Some(bytes) = read_bounded(&directory.join("metadata.json"), MAX_METADATA_BYTES)?
        else {
            return Ok(None);
        };
        let Ok(metadata) = serde_json::from_slice::<CacheMetadata>(&bytes) else {
            return Ok(None);
        };
        if metadata.schema_version != CACHE_SCHEMA
            || metadata.deck_hash != context.deck_hash
            || metadata.card_text_hash != context.card_text_hash
            || metadata.prompt_version != context.prompt_version
            || metadata.prompt_hash != context.prompt_hash
            || metadata.cache_key != context.cache_key
            || metadata.completion_status != "completed"
            || !valid_model_label(&metadata.model_label)
            || !is_digest(&metadata.markdown_sha256)
            || metadata.markdown_file != format!("notes.{}.md", metadata.markdown_sha256)
        {
            return Ok(None);
        }
        // The exact content-addressed basename was checked above. Metadata
        // cannot redirect this read to an absolute path or a parent directory.
        let markdown_path = directory.join(&metadata.markdown_file);
        let Some(bytes) = read_bounded(&markdown_path, MAX_MARKDOWN_BYTES)? else {
            return Ok(None);
        };
        if sha256(&bytes) != metadata.markdown_sha256 {
            return Ok(None);
        }
        let Ok(markdown) = String::from_utf8(bytes) else {
            return Ok(None);
        };
        if !valid_markdown(&markdown) {
            return Ok(None);
        }
        Ok(Some(CachedMemory {
            markdown,
            metadata,
            markdown_path,
        }))
    }

    /// Commit a successful, complete final response. This method cannot infer a
    /// model run's status from prose; the controller is responsible for status.
    /// Notes are committed first and metadata last, with a checksum connecting
    /// them. A crash between those writes leaves an unreferenced note, not a hit.
    pub fn save(
        &self,
        context: &DeckContext,
        markdown: &str,
        model_label: &str,
    ) -> Result<CachedMemory> {
        let directory = self.directory(context)?;
        fs::create_dir_all(&directory)?;
        let _lock = CacheWriteLock::acquire(directory.join(".write.lock"))?;
        self.save_unlocked(context, markdown, model_label)
    }

    /// Commit only if the currently saved revision still equals the one used by
    /// the model. `None` means that learning started without a cached memory.
    /// A conflict returns `Ok(None)` and never overwrites newer notes.
    pub fn save_if_unchanged(
        &self,
        context: &DeckContext,
        expected_sha256: Option<&str>,
        markdown: &str,
        model_label: &str,
    ) -> Result<Option<CachedMemory>> {
        if expected_sha256.is_some_and(|hash| !is_digest(hash)) {
            return Err(Error::InvalidData("invalid expected memory revision"));
        }
        let directory = self.directory(context)?;
        fs::create_dir_all(&directory)?;
        let _lock = CacheWriteLock::acquire(directory.join(".write.lock"))?;
        let current = self.load(context)?;
        if current
            .as_ref()
            .map(|memory| memory.metadata.markdown_sha256.as_str())
            != expected_sha256
        {
            return Ok(None);
        }
        self.save_unlocked(context, markdown, model_label).map(Some)
    }

    fn save_unlocked(
        &self,
        context: &DeckContext,
        markdown: &str,
        model_label: &str,
    ) -> Result<CachedMemory> {
        if !valid_markdown(markdown) {
            return Err(Error::InvalidData(
                "empty, invalid or oversized final deck research",
            ));
        }
        if !valid_model_label(model_label) {
            return Err(Error::InvalidData("invalid deck research model label"));
        }
        let directory = self.directory(context)?;
        fs::create_dir_all(&directory)?;
        let markdown_sha256 = sha256(markdown.as_bytes());
        let markdown_file = format!("notes.{markdown_sha256}.md");
        let markdown_path = directory.join(&markdown_file);
        let metadata = CacheMetadata {
            schema_version: CACHE_SCHEMA,
            deck_hash: context.deck_hash.clone(),
            card_text_hash: context.card_text_hash.clone(),
            prompt_version: context.prompt_version.clone(),
            prompt_hash: context.prompt_hash.clone(),
            cache_key: context.cache_key.clone(),
            completion_status: "completed".into(),
            model_label: model_label.trim().into(),
            created_at_unix_ms: crate::timestamp_ms(),
            markdown_file,
            markdown_sha256,
        };
        atomic_write(&markdown_path, markdown.as_bytes())?;
        atomic_write(
            &directory.join("metadata.json"),
            &serde_json::to_vec_pretty(&metadata)?,
        )?;
        // Old content-addressed notes remain intact: concurrent readers of an
        // earlier metadata version can still validate their matching document.
        Ok(CachedMemory {
            markdown: markdown.into(),
            metadata,
            markdown_path,
        })
    }

    fn directory(&self, context: &DeckContext) -> Result<PathBuf> {
        validate_context(context)?;
        if !is_digest(&context.deck_hash) || !is_digest(&context.cache_key) {
            return Err(Error::InvalidData("invalid deck cache path key"));
        }
        Ok(self.root.join(&context.deck_hash).join(&context.cache_key))
    }
}

// Windows share denial serializes writers across separate assistant instances;
// the OS releases the handle on exit/crash, so a leftover file is not a stale
// lock. Other platforms conservatively use an exclusively created lock file.
struct CacheWriteLock {
    _file: File,
    _path: PathBuf,
}

impl CacheWriteLock {
    fn acquire(path: PathBuf) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.create(true).truncate(false).share_mode(0);
        }
        #[cfg(not(windows))]
        options.create_new(true);
        let file = options.open(&path)?;
        Ok(Self {
            _file: file,
            _path: path,
        })
    }
}

impl Drop for CacheWriteLock {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        let _ = fs::remove_file(&self._path);
    }
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_markdown(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_MARKDOWN_BYTES && !value.contains('\0')
}

fn valid_model_label(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

fn read_bounded(path: &Path, maximum: usize) -> Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if file.metadata()?.len() > maximum as u64 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(maximum as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Ok(None);
    }
    Ok(Some(bytes))
}

struct PendingFile(PathBuf);
impl Drop for PendingFile {
    fn drop(&mut self) {
        // Only the exact file created by this write is eligible for cleanup.
        let _ = fs::remove_file(&self.0);
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let directory = path
        .parent()
        .ok_or(Error::InvalidData("cache path has no parent"))?;
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let pending_path = directory.join(format!(
        ".pending-{}-{}-{sequence}",
        std::process::id(),
        crate::timestamp_ms()
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&pending_path)?;
    let pending = PendingFile(pending_path);
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    // Same-directory rename publishes one complete file. Rust's Windows rename
    // uses replace-existing semantics; a failure preserves the prior metadata.
    fs::rename(&pending.0, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::CardCatalog;
    use crate::{DeckEntry, InitialDeck};

    struct TestRoot(PathBuf);
    impl TestRoot {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join("md-coach-tests/cache")
                .join(format!(
                    ".test-{}-{}-{}",
                    std::process::id(),
                    crate::timestamp_ms(),
                    TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
                ));
            fs::create_dir_all(&root).unwrap();
            Self(root)
        }
        fn store(&self) -> CacheStore {
            CacheStore::new(self.0.clone())
        }
    }
    impl Drop for TestRoot {
        fn drop(&mut self) {
            let allowed = std::env::temp_dir().join("md-coach-tests/cache");
            if let (Ok(root), Ok(allowed)) = (self.0.canonicalize(), allowed.canonicalize()) {
                if root.starts_with(&allowed)
                    && root != allowed
                    && root
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with(".test-"))
                {
                    let _ = fs::remove_dir_all(root);
                }
            }
        }
    }

    fn context(desc: &str) -> DeckContext {
        let catalog = CardCatalog::from_json_str(&serde_json::json!({
            "4007": {"cid":4007,"cn_name":"青眼白龙", "text":{"types":"[怪兽|通常]","desc":desc,"pdesc":""}}
        }).to_string()).unwrap();
        build_deck_context(
            &InitialDeck {
                captured_at_unix_ms: 0,
                main: vec![DeckEntry {
                    cid: 4007,
                    count: 3,
                }],
                extra: vec![],
                fingerprint: String::new(),
                source: "fixture".into(),
            },
            &catalog,
        )
        .unwrap()
    }

    #[test]
    fn successful_final_notes_round_trip_without_replacing_the_full_deck_context() {
        let root = TestRoot::new();
        let store = root.store();
        let deck = context("卡片描述");
        assert!(store.load(&deck).unwrap().is_none());
        let saved = store
            .save(
                &deck,
                "# 卡组心得\n\n需要先确认手牌与资源。",
                "fixture-model",
            )
            .unwrap();
        let loaded = store.load(&deck).unwrap().unwrap();
        assert_eq!(loaded.markdown, saved.markdown);
        assert_eq!(loaded.metadata, saved.metadata);
        assert_eq!(deck.main[0].count, 3);
        assert_eq!(deck.main[0].desc, "卡片描述");
    }

    #[test]
    fn orphaned_notes_and_unfinished_metadata_are_not_cache_hits() {
        let root = TestRoot::new();
        let store = root.store();
        let deck = context("描述");
        let saved = store
            .save(&deck, "# 完整最终心得", "fixture-model")
            .unwrap();
        let metadata_path = saved.markdown_path.parent().unwrap().join("metadata.json");
        fs::remove_file(&metadata_path).unwrap();
        assert!(store.load(&deck).unwrap().is_none());
        let mut pending = saved.metadata;
        pending.completion_status = "cancelled".into();
        fs::write(metadata_path, serde_json::to_vec(&pending).unwrap()).unwrap();
        assert!(store.load(&deck).unwrap().is_none());
        assert!(store.save(&deck, " \n\t", "fixture-model").is_err());
    }

    #[test]
    fn changed_card_text_and_changed_prompt_metadata_cannot_reuse_old_research() {
        let root = TestRoot::new();
        let store = root.store();
        let deck = context("旧描述");
        let saved = store
            .save(&deck, "# 已完成的旧心得", "fixture-model")
            .unwrap();
        let changed = context("新描述");
        assert_eq!(deck.deck_hash, changed.deck_hash);
        assert!(store.load(&changed).unwrap().is_none());
        let path = saved.markdown_path.parent().unwrap().join("metadata.json");
        let mut wrong = saved.metadata;
        wrong.prompt_version = "obsolete-version".into();
        fs::write(path, serde_json::to_vec(&wrong).unwrap()).unwrap();
        assert!(store.load(&deck).unwrap().is_none());
    }

    #[test]
    fn corrupted_markdown_and_metadata_path_traversal_fail_closed() {
        let root = TestRoot::new();
        let store = root.store();
        let deck = context("描述");
        let saved = store.save(&deck, "# 已完成心得", "fixture-model").unwrap();
        fs::write(&saved.markdown_path, "不同内容").unwrap();
        assert!(store.load(&deck).unwrap().is_none());
        let path = saved.markdown_path.parent().unwrap().join("metadata.json");
        let mut malicious = saved.metadata;
        malicious.markdown_file = "../../unrelated.md".into();
        fs::write(path, serde_json::to_vec(&malicious).unwrap()).unwrap();
        assert!(store.load(&deck).unwrap().is_none());
    }

    #[test]
    fn a_new_commit_keeps_old_notes_intact_and_publishes_matching_new_metadata() {
        let root = TestRoot::new();
        let store = root.store();
        let deck = context("描述");
        let first = store
            .save(&deck, "# 第一版完整心得", "fixture-model")
            .unwrap();
        let second = store
            .save(&deck, "# 第二版完整心得", "fixture-model")
            .unwrap();
        assert_ne!(first.markdown_path, second.markdown_path);
        assert_eq!(
            fs::read_to_string(&first.markdown_path).unwrap(),
            first.markdown
        );
        assert_eq!(
            store.load(&deck).unwrap().unwrap().markdown,
            second.markdown
        );
    }

    #[test]
    fn decision_reuses_successful_cache_and_only_a_miss_permits_learning() {
        let root = TestRoot::new();
        let store = root.store();
        let deck = context("完整卡片描述");
        assert!(matches!(store.decide(&deck).unwrap(), CacheDecision::Learn));
        store
            .save(&deck, "# 已完成且可复用的心得", "fixture-model")
            .unwrap();
        for _ in 0..2 {
            match store.decide(&deck).unwrap() {
                CacheDecision::Reuse(memory) => {
                    assert_eq!(memory.markdown, "# 已完成且可复用的心得");
                    assert_eq!(memory.metadata.cache_key, deck.cache_key);
                }
                CacheDecision::Learn => panic!("a valid cache hit must not request learning"),
            }
        }
    }

    #[test]
    fn cache_io_failure_is_an_error_and_never_a_learning_decision() {
        let root = TestRoot::new();
        let store = root.store();
        let deck = context("完整卡片描述");
        // Deterministic storage error without changing filesystem permissions.
        let directory = store.directory(&deck).unwrap();
        fs::create_dir_all(directory.join("metadata.json")).unwrap();
        assert!(matches!(store.decide(&deck), Err(Error::Io(_))));
    }

    #[test]
    fn conditional_updates_never_overwrite_a_newer_revision() {
        let root = TestRoot::new();
        let store = root.store();
        let deck = context("描述");
        let old = store.save(&deck, "旧记录", "fixture-model").unwrap();
        let newer = store
            .save(&deck, "另一个已完成请求的新记录", "fixture-model")
            .unwrap();
        assert!(store
            .save_if_unchanged(
                &deck,
                Some(&old.metadata.markdown_sha256),
                "过期更新",
                "fixture-model"
            )
            .unwrap()
            .is_none());
        assert!(store
            .save_if_unchanged(&deck, None, "迟到的初始学习", "fixture-model")
            .unwrap()
            .is_none());
        assert_eq!(store.load(&deck).unwrap().unwrap().markdown, newer.markdown);
    }

    #[test]
    fn writer_contention_preserves_the_previous_committed_memory() {
        let root = TestRoot::new();
        let store = root.store();
        let deck = context("描述");
        let old = store.save(&deck, "旧记录", "fixture-model").unwrap();
        let _lock =
            CacheWriteLock::acquire(store.directory(&deck).unwrap().join(".write.lock")).unwrap();
        assert!(store
            .save_if_unchanged(
                &deck,
                Some(&old.metadata.markdown_sha256),
                "新记录",
                "fixture-model"
            )
            .is_err());
        assert_eq!(store.load(&deck).unwrap().unwrap().markdown, old.markdown);
    }
}
