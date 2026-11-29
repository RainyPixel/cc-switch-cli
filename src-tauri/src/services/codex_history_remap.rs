//! Reassign local Codex history without moving any of the indexed rollout bytes.
use crate::codex_history_migration::lock_codex_history_files;
use crate::codex_state_db::{effective_codex_sqlite_home, CODEX_STATE_DB_FILENAME};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use serde_json::{value::RawValue, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use uuid::Uuid;

const HEADER_LIMIT: u64 = 8 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct HistoryRemapReport {
    pub message: String,
    pub incomplete: bool,
}

#[derive(PartialEq, Eq)]
struct Owner {
    user: String,
    account: String,
}

#[derive(Deserialize)]
struct RolloutHeader<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(borrow)]
    payload: SessionMeta<'a>,
}

#[derive(Deserialize)]
struct SessionMeta<'a> {
    id: &'a str,
    #[serde(borrow)]
    creator_user_id: Option<&'a RawValue>,
    #[serde(borrow)]
    creator_account_id: Option<&'a RawValue>,
}

#[derive(Default)]
struct Summary {
    remapped: usize,
    skipped: usize,
    first_issue: Option<String>,
}

impl Summary {
    fn skipped(&mut self, subject: &Path, error: &dyn std::fmt::Display) {
        if self.first_issue.is_none() {
            let label = subject.file_name().unwrap_or(subject.as_os_str());
            self.first_issue = Some(format!("{}: {error}", label.to_string_lossy()));
        }
        if self.skipped < 3 {
            log::warn!(
                "Could not remap Codex history at {}: {error}",
                subject.display()
            );
        }
        self.skipped += 1;
    }
}

pub(crate) struct HistoryRemap {
    home: PathBuf,
    sqlite_home: Option<String>,
    owner: Result<Owner, &'static str>,
}

impl HistoryRemap {
    pub(crate) fn prepare(home: &Path, config: &toml::Value, auth: &Value) -> Option<Self> {
        if std::env::var("CC_SWITCH_CODEX_REMAP_HISTORY").as_deref() != Ok("1") {
            return None;
        }
        Some(Self {
            home: home.to_owned(),
            sqlite_home: config
                .get("sqlite_home")
                .and_then(toml::Value::as_str)
                .map(str::to_owned),
            owner: read_owner(auth),
        })
    }

    pub(crate) async fn run(self) -> HistoryRemapReport {
        let result = tokio::task::spawn_blocking(move || self.apply()).await;
        let (message, incomplete) = match result.map_err(anyhow::Error::from).and_then(|result| result) {
            Ok(Summary { remapped, skipped, first_issue: Some(issue) }) => (
                format!("Codex history: {remapped} local sessions remapped, {skipped} skipped. First issue: {issue}"),
                true,
            ),
            Ok(Summary { remapped, .. }) => (format!("Codex history: {remapped} local sessions remapped."), false),
            Err(error) => (format!("Codex history could not be remapped: {error}"), true),
        };
        HistoryRemapReport {
            message,
            incomplete,
        }
    }

    fn apply(self) -> anyhow::Result<Summary> {
        let owner = self.owner.map_err(anyhow::Error::msg)?;
        let home = self.home.canonicalize()?;
        let sqlite_home = effective_codex_sqlite_home(&home, self.sqlite_home.as_deref());
        let _activation = lock_codex_history_files(&home)?;
        let live: Value = serde_json::from_slice(&fs::read(home.join("auth.json"))?)?;
        let live_owner = read_owner(&live).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            live_owner == owner,
            "a different Codex account is already active"
        );
        remap(&home, &sqlite_home, &owner)
    }
}

fn read_owner(auth: &Value) -> Result<Owner, &'static str> {
    Ok(Owner {
        user: auth
            .pointer("/tokens/id_token")
            .and_then(Value::as_str)
            .and_then(crate::proxy::providers::codex_oauth_auth::chatgpt_user_id_from_id_token)
            .ok_or("missing ChatGPT user ID")?,
        account: auth
            .pointer("/tokens/account_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or("missing ChatGPT account ID")?
            .to_owned(),
    })
}

fn remap(home: &Path, sqlite_home: &Path, owner: &Owner) -> anyhow::Result<Summary> {
    let mut summary = Summary::default();
    let mut rollouts = BTreeMap::new();
    collect_rollouts(&home.join("sessions"), &mut rollouts, &mut summary);
    collect_rollouts(&home.join("archived_sessions"), &mut rollouts, &mut summary);
    if rollouts.is_empty() {
        return Ok(summary);
    }

    let db = open_state_db(sqlite_home)?;
    let lock_dir = home.join("thread-writer-locks");
    fs::create_dir_all(&lock_dir)?;
    for (id, paths) in rollouts {
        match remap_thread(home, &lock_dir, &db, id, &paths, owner) {
            Ok(true) => summary.remapped += 1,
            Ok(false) => {}
            Err(error) => summary.skipped(paths.first().expect("thread has a rollout"), &error),
        }
    }
    Ok(summary)
}

fn open_state_db(sqlite_home: &Path) -> anyhow::Result<Connection> {
    let path = sqlite_home.join(CODEX_STATE_DB_FILENAME);
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|error| {
            anyhow::anyhow!(
                "could not open Codex history index {}: {error}",
                path.display()
            )
        })?;
    connection.prepare(
        "SELECT rollout_path, creator_user_id, creator_account_id FROM threads WHERE id = ?1",
    )?;
    Ok(connection)
}

fn collect_rollouts(
    dir: &Path,
    rollouts: &mut BTreeMap<Uuid, BTreeSet<PathBuf>>,
    summary: &mut Summary,
) {
    let entries = match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => fs::read_dir(dir),
        Ok(_) => {
            summary.skipped(dir, &"expected a local sessions directory");
            return;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => Err(error),
    };
    let entries = match entries {
        Ok(entries) => entries,
        Err(error) => {
            summary.skipped(dir, &error);
            return;
        }
    };
    for item in entries {
        let entry = match item {
            Ok(entry) => entry,
            Err(error) => {
                summary.skipped(dir, &error);
                continue;
            }
        };
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => collect_rollouts(&path, rollouts, summary),
            Ok(kind) if kind.is_file() && is_rollout(&path) => match read_thread_id(&path) {
                Ok(id) => {
                    rollouts.entry(id).or_default().insert(plain_path(&path));
                }
                Err(error) => summary.skipped(&path, &error),
            },
            Ok(_) => {}
            Err(error) => summary.skipped(&path, &error),
        }
    }
}

fn is_rollout(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.starts_with("rollout-")
                && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
        })
}

fn open_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn input(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular rollout file"));
    }
    Ok(file)
}

fn is_compressed(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst")
}

fn read_thread_id(path: &Path) -> anyhow::Result<Uuid> {
    let (file, compressed) = open_rollout(&plain_path(path))?;
    let line = if compressed {
        read_header(&mut BufReader::new(zstd::Decoder::new(file)?))?
    } else {
        read_header(&mut BufReader::new(file))?
    };
    Ok(Uuid::parse_str(parse_header(&line)?.id)?)
}

fn read_header(reader: &mut impl BufRead) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    if reader.take(HEADER_LIMIT).read_until(b'\n', &mut line)? == 0 || !line.ends_with(b"\n") {
        return Err(io::Error::other("missing complete rollout header"));
    }
    Ok(line)
}

fn parse_header(line: &[u8]) -> anyhow::Result<SessionMeta<'_>> {
    let header: RolloutHeader<'_> = serde_json::from_slice(line)?;
    anyhow::ensure!(
        header.kind == "session_meta",
        "expected a session_meta header"
    );
    Ok(header.payload)
}

fn remap_thread(
    home: &Path,
    lock_dir: &Path,
    db: &Connection,
    id: Uuid,
    paths: &BTreeSet<PathBuf>,
    owner: &Owner,
) -> anyhow::Result<bool> {
    let _writer = {
        // Codex removes stale writer lock files under exclusive home coordination.
        let coordination = open_lock(&lock_dir.join(".coordination.lock"))?;
        coordination.try_lock_shared()?;
        let lock = open_lock(&lock_dir.join(format!("{id}.lock")))?;
        lock.try_lock()
            .map_err(|error| anyhow::anyhow!("could not acquire the Codex writer lock: {error}"))?;
        lock
    };
    anyhow::ensure!(
        !home
            .join("rollout-migrations")
            .join(format!("{id}.pending"))
            .try_exists()?,
        "Codex rollout migration is in progress",
    );

    let id_text = id.to_string();
    let (indexed_path, indexed_user, indexed_account): (String, Option<String>, Option<String>) =
        db.query_row(
            "SELECT rollout_path, creator_user_id, creator_account_id FROM threads WHERE id = ?1",
            [&id_text],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or_else(|| anyhow::anyhow!("session is absent from the Codex history index"))?;
    let indexed = plain_path(Path::new(&indexed_path));
    let indexed = indexed
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .and_then(|parent| indexed.file_name().map(|name| parent.join(name)))
        .unwrap_or(indexed);
    anyhow::ensure!(
        paths.contains(&indexed),
        "Codex points to another rollout for this session"
    );

    let mut pending = Vec::new();
    let mut materialized = Vec::new();
    let mut attributed = indexed_user.is_some() || indexed_account.is_some();
    for path in paths {
        let (file, compressed) = open_rollout(path)?;
        let mut reader: Box<dyn BufRead> = if compressed {
            Box::new(BufReader::new(zstd::Decoder::new(&file)?))
        } else {
            Box::new(BufReader::new(&file))
        };
        let header = read_header(&mut reader)?;
        let meta = parse_header(&header)?;
        let header_has_owner = meta.creator_user_id.is_some() || meta.creator_account_id.is_some();
        attributed |= header_has_owner;
        let replacement = replace_owner(&header, id, owner)?;
        if header_has_owner && (!compressed || replacement.is_some()) {
            materialized.push(path);
        }
        if let Some(replacement) = replacement {
            let output = stage_rollout(path, &file, &replacement, reader, compressed)?;
            pending.push((path, output, compressed));
        }
    }
    let mut changed = !pending.is_empty();
    for (path, replacement, compressed) in pending {
        publish_rollout(path, id, owner, replacement, compressed)?;
    }
    for path in materialized {
        // Plain is authoritative once published. This also repairs an
        // interruption after publication but before removing the old sibling.
        match fs::remove_file(compressed_path(path)) {
            Ok(()) => changed = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if attributed
        && (indexed_user.as_ref() != Some(&owner.user)
            || indexed_account.as_ref() != Some(&owner.account))
    {
        let updated = db.execute(
            "UPDATE threads SET creator_user_id = ?1, creator_account_id = ?2
             WHERE id = ?3 AND rollout_path = ?4",
            (&owner.user, &owner.account, id_text, indexed_path),
        )?;
        anyhow::ensure!(
            updated == 1,
            "Codex changed the indexed rollout during remap"
        );
        changed = true;
    }
    Ok(changed)
}

fn plain_path(path: &Path) -> PathBuf {
    if is_compressed(path) {
        path.with_extension("")
    } else {
        path.to_path_buf()
    }
}

fn compressed_path(path: &Path) -> PathBuf {
    path.with_extension("jsonl.zst")
}

fn open_rollout(plain: &Path) -> io::Result<(File, bool)> {
    match input(plain) {
        Ok(file) => Ok((file, false)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match input(&compressed_path(plain)) {
                Ok(file) => Ok((file, true)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // Codex may have published and switched to plain since our first open.
                    input(plain).map(|file| (file, false))
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn stage_rollout(
    path: &Path,
    mut source: &File,
    header: &[u8],
    mut reader: Box<dyn BufRead + '_>,
    compressed: bool,
) -> anyhow::Result<NamedTempFile> {
    let mut output = NamedTempFile::new_in(path.parent().expect("rollout has a parent"))?;
    if compressed {
        output.write_all(header)?;
        io::copy(&mut reader, output.as_file_mut())?;
    } else {
        drop(reader);
        source.rewind()?;
        io::copy(&mut source, output.as_file_mut())?;
        output.as_file_mut().rewind()?;
        output.write_all(header)?;
    }
    let metadata = source.metadata()?;
    let file = output.as_file();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let destination = file.metadata()?;
        if (metadata.uid(), metadata.gid()) != (destination.uid(), destination.gid()) {
            std::os::unix::fs::fchown(file, Some(metadata.uid()), Some(metadata.gid()))?;
        }
    }
    file.set_permissions(metadata.permissions())?;
    file.set_times(FileTimes::new().set_modified(metadata.modified()?))?;
    file.sync_all()?;
    Ok(output)
}

fn publish_rollout(
    path: &Path,
    id: Uuid,
    owner: &Owner,
    replacement: NamedTempFile,
    compressed: bool,
) -> anyhow::Result<()> {
    if compressed {
        // A Codex fork can decode this .zst without a writer lock. Publish plain
        // with the same no-clobber rule so a late decode cannot restore old IDs.
        if let Err(error) = replacement.persist_noclobber(path) {
            if error.error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
            let source = input(path)?;
            let mut reader = Box::new(BufReader::new(&source));
            let header = read_header(&mut reader)?;
            if let Some(header) = replace_owner(&header, id, owner)? {
                stage_rollout(path, &source, &header, reader, false)?.persist(path)?;
            }
        }
    } else {
        replacement.persist(path)?;
    }
    #[cfg(unix)]
    File::open(path.parent().expect("rollout has a parent"))?.sync_all()?;
    Ok(())
}

fn replace_owner(line: &[u8], id: Uuid, owner: &Owner) -> anyhow::Result<Option<Vec<u8>>> {
    let meta = parse_header(line)?;
    anyhow::ensure!(
        Uuid::parse_str(meta.id)? == id,
        "rollout session ID changed"
    );

    let mut edits = Vec::new();
    for (previous, next) in [
        (meta.creator_user_id, &owner.user),
        (meta.creator_account_id, &owner.account),
    ] {
        if let Some(previous) = previous {
            let old: String = serde_json::from_str(previous.get())?;
            if old != *next {
                // RawValue borrows its bytes from this exact input slice.
                let start = previous.get().as_ptr() as usize - line.as_ptr() as usize;
                edits.push((
                    start,
                    start + previous.get().len(),
                    serde_json::to_vec(next)?,
                ));
            }
        }
    }
    if edits.is_empty() {
        return Ok(None);
    }
    edits.sort_unstable_by_key(|edit| edit.0);
    let end = line
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .unwrap()
        + 1;
    let mut replacement = Vec::with_capacity(line.len());
    let mut cursor = 0;
    for (start, end, data) in edits {
        replacement.extend_from_slice(&line[cursor..start]);
        replacement.extend_from_slice(&data);
        cursor = end;
    }
    replacement.extend_from_slice(&line[cursor..end]);
    // Paginated history and fork lineage use offsets into the decoded byte stream.
    let newline = if line.ends_with(b"\r\n") {
        b"\r\n".as_slice()
    } else {
        b"\n"
    };
    let size = line.len() - newline.len();
    anyhow::ensure!(
        replacement.len() <= size,
        "new owner does not fit the original header"
    );
    replacement.resize(size, b' ');
    replacement.extend_from_slice(newline);
    Ok(Some(replacement))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TAIL: &[u8] = b"{\"type\":\"response_item\",\"payload\":{\"test\":1}}\n";

    fn owner(user: &str, account: &str) -> Owner {
        Owner {
            user: user.into(),
            account: account.into(),
        }
    }

    fn fixture(path: &Path, id: Uuid, scoped: bool) -> Vec<u8> {
        let header = json!({
            "type": "session_meta",
            "payload": {
                "id": id.to_string(),
                "account_scoped": scoped,
                "creator_account_id": "account-before",
                "creator_user_id": "user-before",
                "model_provider": "openai",
                "unknown": {"keep": "\u{2603}"}
            }
        });
        let mut data = serde_json::to_vec(&header).unwrap();
        data.push(b'\n');
        data.extend_from_slice(TAIL);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        if is_compressed(path) {
            fs::write(path, zstd::encode_all(data.as_slice(), 3).unwrap()).unwrap();
        } else {
            fs::write(path, &data).unwrap();
        }
        data
    }

    fn index_thread(sqlite: &Path, id: Uuid, rollout: &Path) -> Connection {
        let db = Connection::open(sqlite.join("state_5.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads (
            id TEXT PRIMARY KEY, rollout_path TEXT, creator_user_id TEXT, creator_account_id TEXT, updated_at INTEGER
        )").unwrap();
        db.execute(
            "INSERT INTO threads VALUES (?1, ?2, 'user-before', 'account-before', 17)",
            (id.to_string(), rollout.to_str().unwrap()),
        )
        .unwrap();
        db
    }

    fn ensure_remapped(path: &Path, original: &[u8], expected: &Owner, scoped: bool) {
        let mut bytes = fs::read(path).unwrap();
        if is_compressed(path) {
            bytes = zstd::decode_all(bytes.as_slice()).unwrap();
        }
        assert_eq!(bytes.len(), original.len());
        assert_eq!(&bytes[original.len() - TAIL.len()..], TAIL);
        let header = &bytes[..bytes.len() - TAIL.len()];
        let original_header = &original[..original.len() - TAIL.len()];
        let mut expected_header: Value = serde_json::from_slice(original_header).unwrap();
        assert_eq!(expected_header["payload"]["account_scoped"], scoped);
        expected_header["payload"]["creator_account_id"] = json!(expected.account);
        expected_header["payload"]["creator_user_id"] = json!(expected.user);
        assert_eq!(
            serde_json::from_slice::<Value>(header).unwrap(),
            expected_header
        );
    }

    #[test]
    fn remaps_archived_compressed_and_reverted_rollouts_with_the_same_offsets() {
        let home = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let active = home
            .path()
            .join(format!("sessions/rollout-{id}_{}.jsonl", Uuid::new_v4()));
        let original = home
            .path()
            .join(format!("archived_sessions/rollout-{id}.jsonl.zst"));
        let active_data = fixture(&active, id, false);
        let original_data = fixture(&original, id, true);
        let mtime = fs::metadata(&active).unwrap().modified().unwrap();

        let sqlite = tempfile::tempdir().unwrap();
        let db = index_thread(sqlite.path(), id, &active);
        let target = owner("user-new", "account-new");

        let result = remap(home.path(), sqlite.path(), &target).unwrap();
        assert_eq!((result.remapped, result.skipped), (1, 0));
        ensure_remapped(&active, &active_data, &target, false);
        let unpacked = plain_path(&original);
        assert!(!original.exists());
        ensure_remapped(&unpacked, &original_data, &target, true);
        assert_eq!(fs::metadata(&active).unwrap().modified().unwrap(), mtime);
        let index = || {
            db.query_row(
                "SELECT creator_user_id, creator_account_id, updated_at FROM threads",
                [],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i32>(2)?,
                    ))
                },
            )
            .unwrap()
        };
        assert_eq!(
            index(),
            ("user-new".to_owned(), "account-new".to_owned(), 17)
        );

        fs::write(
            &original,
            zstd::encode_all(original_data.as_slice(), 3).unwrap(),
        )
        .unwrap();
        db.execute(
            "UPDATE threads SET creator_account_id = 'account-before'",
            [],
        )
        .unwrap();
        assert_eq!(
            remap(home.path(), sqlite.path(), &target).unwrap().remapped,
            1
        );
        assert!(!original.exists());
        assert_eq!(
            index(),
            ("user-new".to_owned(), "account-new".to_owned(), 17)
        );

        let original_owner = owner("user-before", "account-before");
        assert_eq!(
            remap(home.path(), sqlite.path(), &original_owner)
                .unwrap()
                .remapped,
            1
        );
        assert_eq!(fs::read(&active).unwrap(), active_data);
        assert_eq!(fs::read(&unpacked).unwrap(), original_data);
    }

    #[test]
    fn skips_active_writer_and_retries_after_close() {
        let home = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let path = home.path().join(format!("sessions/rollout-{id}.jsonl"));
        let before = fixture(&path, id, true);
        let _index = index_thread(home.path(), id, &path);
        let lock_dir = home.path().join("thread-writer-locks");
        fs::create_dir(&lock_dir).unwrap();
        let writer = open_lock(&lock_dir.join(format!("{id}.lock"))).unwrap();
        writer.try_lock().unwrap();
        let target = owner("user-new", "account-new");

        let skipped = remap(home.path(), home.path(), &target).unwrap();
        assert_eq!((skipped.remapped, skipped.skipped), (0, 1));
        assert_eq!(fs::read(&path).unwrap(), before);

        drop(writer);
        let retry = remap(home.path(), home.path(), &target).unwrap();
        assert_eq!((retry.remapped, retry.skipped), (1, 0));
        ensure_remapped(&path, &before, &target, true);
    }

    #[test]
    fn publishes_updated_header_when_codex_materialized_the_original_first() {
        let home = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let path = home.path().join(format!("rollout-{id}.jsonl"));
        let compressed = compressed_path(&path);
        let original = fixture(&compressed, id, true);
        let target = owner("user-new", "account-new");
        let source = input(&compressed).unwrap();
        let mut reader = Box::new(BufReader::new(zstd::Decoder::new(&source).unwrap()));
        let header = read_header(&mut reader).unwrap();
        let replacement = replace_owner(&header, id, &target).unwrap().unwrap();
        let staged = stage_rollout(&path, &source, &replacement, reader, true).unwrap();
        fs::write(&path, &original).unwrap();
        fs::remove_file(&compressed).unwrap();

        publish_rollout(&path, id, &target, staged, true).unwrap();

        ensure_remapped(&path, &original, &target, true);
    }

    #[test]
    fn leaves_unindexed_rollout_untouched_until_codex_indexes_it() {
        let home = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let path = home.path().join(format!("sessions/rollout-{id}.jsonl"));
        let before = fixture(&path, id, true);
        let db = index_thread(home.path(), id, &path);
        db.execute("DELETE FROM threads", []).unwrap();
        let summary = remap(home.path(), home.path(), &owner("user-new", "account-new")).unwrap();
        assert_eq!((summary.remapped, summary.skipped), (0, 1));
        assert!(summary
            .first_issue
            .unwrap()
            .contains("absent from the Codex history index"));
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn leaves_a_thread_untouched_when_an_identity_cannot_fit() {
        let home = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let path = home.path().join(format!("sessions/rollout-{id}.jsonl"));
        let before = fixture(&path, id, true);
        let _index = index_thread(home.path(), id, &path);
        let target = owner("user-identifier-that-is-too-long", "account-new");
        let summary = remap(home.path(), home.path(), &target).unwrap();
        assert_eq!((summary.remapped, summary.skipped), (0, 1));
        assert_eq!(fs::read(path).unwrap(), before);
    }
}
