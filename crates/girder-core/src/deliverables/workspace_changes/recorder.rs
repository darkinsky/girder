//! Per-Session turn recorder: snapshots, captures, the turn-end diff, and live records.
//!
//! Upstream `packages/deliverables/workspace-changes/src/recorder.ts`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Mutex;

use super::capture::{Capture, capture_file, is_binary, same_capture};
use super::compare::compare_text;
use super::git::{
    GitRunner, GitWorkspace, blob_text, diff_trees, gitlink_paths, ignored_paths,
    locate_git_workspace, snapshot_tree, tree_blob,
};
use super::paths::{
    canonical_path, display_path_of, durable_path_of, is_inside, is_temporary_path,
    temporary_roots, to_posix,
};
use super::types::{
    SnapshotIds, WorkspaceChangedFile, WorkspaceChangesConfig, WorkspaceChangesSummary,
    WorkspaceFileDiff,
};
use crate::session::{Session, SessionEvent};

/// Facts shared by every recorder of one Host instance.
#[derive(Clone)]
pub struct RecorderEnvironment {
    /// Git runner, or `None` when git is unavailable.
    pub git: Option<GitRunner>,
    /// Directory that receives each Session's temporary directory.
    pub temp_root: PathBuf,
    /// Bounds.
    pub config: WorkspaceChangesConfig,
}

#[derive(Clone)]
struct Paths {
    cwd: PathBuf,
    home: PathBuf,
    temporary_roots: Vec<PathBuf>,
}

#[derive(Clone)]
struct Repository {
    git: GitRunner,
    workspace: GitWorkspace,
}

#[derive(Clone)]
enum Baseline {
    None,
    Failed,
    Ready {
        repository: Repository,
        tree: String,
    },
}

#[derive(Clone)]
enum ContentSource {
    Absent,
    File(PathBuf),
    Snapshot {
        repository: Repository,
        tree: String,
        path: String,
    },
}

#[derive(Clone)]
enum FileSources {
    Refusal(&'static str),
    Sides {
        before: ContentSource,
        after: ContentSource,
    },
}

struct TurnRecord {
    summary: WorkspaceChangesSummary,
    sources: Vec<FileSources>,
}

struct TurnState {
    turn: u64,
    cwd: String,
    paths: Option<Paths>,
    baseline: Baseline,
    captures: HashMap<PathBuf, Capture>,
    last_tool_result_seq: i64,
    attempted_after_seq: i64,
    recorded_after_seq: i64,
}

impl TurnState {
    fn fresh(turn: u64, cwd: String) -> Self {
        Self {
            turn,
            cwd,
            paths: None,
            baseline: Baseline::None,
            captures: HashMap::new(),
            last_tool_result_seq: -1,
            attempted_after_seq: -1,
            recorded_after_seq: -1,
        }
    }
}

struct Inner {
    cwd: String,
    state: TurnState,
    host: Option<(PathBuf, Vec<PathBuf>)>,
    repositories: HashMap<PathBuf, Repository>,
    scratch: Option<PathBuf>,
    git_scratch: Option<PathBuf>,
    records: HashMap<u64, TurnRecord>,
}

/// Serializes one Session's recording work.
pub struct TurnRecorder {
    session: Arc<dyn Session>,
    env: RecorderEnvironment,
    inner: Mutex<Inner>,
    disposed: AtomicBool,
}

impl TurnRecorder {
    /// Builds a recorder for `session` working in `cwd`.
    #[must_use]
    pub fn new(session: Arc<dyn Session>, cwd: String, env: RecorderEnvironment) -> Self {
        Self {
            session,
            env,
            inner: Mutex::new(Inner {
                cwd: cwd.clone(),
                state: TurnState::fresh(0, cwd),
                host: None,
                repositories: HashMap::new(),
                scratch: None,
                git_scratch: None,
                records: HashMap::new(),
            }),
            disposed: AtomicBool::new(false),
        }
    }

    /// Record that the Session works in another directory from now on.
    pub async fn move_to(&self, cwd: String) {
        self.inner.lock().await.cwd = cwd;
    }

    /// Open a turn with fresh per-turn state and take its baseline snapshot.
    pub async fn start(&self, turn: u64) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let mut inner = self.inner.lock().await;
        let cwd = inner.cwd.clone();
        inner.state = TurnState::fresh(turn, cwd.clone());
        if let Err(error) = self.start_locked(&mut inner, &cwd).await {
            inner.state.baseline = Baseline::Failed;
            eprintln!("workspace-changes: {error}");
        }
    }

    async fn start_locked(&self, inner: &mut Inner, cwd: &str) -> Result<(), String> {
        if inner.host.is_none() {
            let home = canonical_path(&dirs_home()).await;
            inner.host = Some((home, temporary_roots().await));
        }
        let (home, temporary) = inner.host.clone().expect("host");
        let canonical_cwd = canonical_path(Path::new(cwd)).await;
        inner.state.paths = Some(Paths {
            cwd: canonical_cwd.clone(),
            home,
            temporary_roots: temporary,
        });
        let Some(repository) = self.locate(inner, &canonical_cwd).await? else {
            inner.state.baseline = Baseline::None;
            return Ok(());
        };
        let tree = snapshot_tree(&repository.git, &repository.workspace).await?;
        inner.state.baseline = Baseline::Ready { repository, tree };
        Ok(())
    }

    /// Capture the path a file tool is about to mutate.
    pub async fn capture(&self, path: &Path) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let mut inner = self.inner.lock().await;
        if inner.state.paths.is_none() {
            return;
        }
        let absolute = canonical_path(path).await;
        if inner.state.captures.contains_key(&absolute) {
            return;
        }
        let scratch = match self.scratch_dir(&mut inner).await {
            Ok(dir) => dir,
            Err(error) => {
                eprintln!("workspace-changes: {error}");
                return;
            }
        };
        match capture_file(
            &absolute,
            &scratch.join("captures"),
            self.env.config.max_file_bytes,
        )
        .await
        {
            Ok(Some(capture)) => {
                inner.state.captures.insert(absolute, capture);
            }
            Ok(None) => {}
            Err(error) => eprintln!("workspace-changes: {error}"),
        }
    }

    /// Resolves once every in-flight snapshot, capture, and record has settled.
    pub async fn settled(&self) {
        let _guard = self.inner.lock().await;
    }

    /// Remember a settled tool result.
    pub async fn observe_tool_result(&self) {
        let mut inner = self.inner.lock().await;
        let seq = self
            .session
            .replay()
            .await
            .map(|events| events.len() as i64 - 1)
            .unwrap_or(-1);
        inner.state.last_tool_result_seq = seq;
    }

    /// Record the turn's changes inside the turn, before `turn/end` commits.
    pub async fn stopping(&self, turn: u64) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let mut inner = self.inner.lock().await;
        if turn != inner.state.turn {
            return;
        }
        if let Err(error) = self.record(&mut inner).await {
            eprintln!("workspace-changes: {error}");
        }
    }

    /// Record after `turn/end` unless a record was already attempted after the last tool result.
    pub async fn end(&self, turn: u64) {
        if self.disposed.load(Ordering::SeqCst) {
            return;
        }
        let mut inner = self.inner.lock().await;
        if turn != inner.state.turn
            || inner.state.attempted_after_seq >= inner.state.last_tool_result_seq
        {
            return;
        }
        if let Err(error) = self.record(&mut inner).await {
            eprintln!("workspace-changes: {error}");
        }
    }

    /// The summary announced by one `workspace/changes` event.
    pub async fn summary(&self, seq: u64) -> Option<WorkspaceChangesSummary> {
        self.inner
            .lock()
            .await
            .records
            .get(&seq)
            .map(|record| record.summary.clone())
    }

    /// Compare one listed file's contents at turn start and turn end.
    pub async fn diff(&self, seq: u64, index: usize) -> Result<Option<WorkspaceFileDiff>, String> {
        if self.disposed.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let inner = self.inner.lock().await;
        let Some(record) = inner.records.get(&seq) else {
            return Ok(None);
        };
        let Some(file) = record.summary.files.get(index) else {
            return Ok(None);
        };
        let Some(sources) = record.sources.get(index) else {
            return Ok(None);
        };
        let path = file.path.clone();
        let display = file.display.clone();
        match sources {
            FileSources::Refusal(kind) if *kind == "binary" => {
                Ok(Some(WorkspaceFileDiff::Binary { path, display }))
            }
            FileSources::Refusal(_) => Ok(Some(WorkspaceFileDiff::Oversized { path, display })),
            FileSources::Sides { before, after } => {
                let before_text = self.read_side(before).await?;
                let after_text = self.read_side(after).await?;
                if matches!(before_text, SideText::Oversized)
                    || matches!(after_text, SideText::Oversized)
                {
                    return Ok(Some(WorkspaceFileDiff::Oversized { path, display }));
                }
                let before_opt = before_text.into_option();
                let after_opt = after_text.into_option();
                let comparison = compare_text(
                    before_opt.as_deref(),
                    after_opt.as_deref(),
                    self.env.config.diff_timeout_ms,
                );
                Ok(Some(WorkspaceFileDiff::Text {
                    path,
                    display,
                    before: before_opt.is_some(),
                    after: after_opt.is_some(),
                    hunks: comparison.hunks,
                    coarse: comparison.coarse,
                }))
            }
        }
    }

    /// Abort queued work, forget every record, and remove the temporary directory.
    pub async fn dispose(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        let mut inner = self.inner.lock().await;
        inner.records.clear();
        if let Some(scratch) = inner.scratch.take() {
            let _ = tokio::fs::remove_dir_all(scratch).await;
        }
        if let Some(scratch) = inner.git_scratch.take()
            && let Some(world) = crate::e2b::host::current_world().await
        {
            let spelled = scratch.to_string_lossy();
            let _ = world
                .mount
                .subprocess
                .run_control(&format!(
                    "rm -rf -- {}",
                    crate::e2b::quote_e2b_shell_arg(&spelled)
                ))
                .await;
        }
    }

    async fn scratch_dir(&self, inner: &mut Inner) -> Result<PathBuf, String> {
        if let Some(scratch) = &inner.scratch {
            return Ok(scratch.clone());
        }
        tokio::fs::create_dir_all(&self.env.temp_root)
            .await
            .map_err(|error| error.to_string())?;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = self.env.temp_root.join(format!(
            "girder-workspace-changes-{}-{}-{}",
            std::process::id(),
            crate::now_millis(),
            n
        ));
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|error| error.to_string())?;
        inner.scratch = Some(dir.clone());
        Ok(dir)
    }

    async fn git_scratch_dir(&self, inner: &mut Inner) -> Result<PathBuf, String> {
        if crate::e2b::host::e2b_active() {
            let Some(world) = crate::e2b::host::current_world().await else {
                return Err("E2B filesystem is unavailable".to_owned());
            };
            if let Some(scratch) = &inner.git_scratch {
                return Ok(scratch.clone());
            }
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = PathBuf::from(format!(
                "{}/workspace-changes-{}-{}-{}",
                world.mount.runtime.runtime_root(),
                std::process::id(),
                crate::now_millis(),
                n
            ));
            let spelled = dir.to_string_lossy();
            let created = world
                .mount
                .subprocess
                .run_control(&format!(
                    "mkdir -p -- {}",
                    crate::e2b::quote_e2b_shell_arg(&spelled)
                ))
                .await
                .map_err(|error| error.to_string())?;
            if created.exit_code != Some(0) {
                return Err(format!(
                    "cannot create sandbox git scratch `{spelled}`: {}",
                    created.stderr.trim()
                ));
            }
            inner.git_scratch = Some(dir.clone());
            return Ok(dir);
        }
        self.scratch_dir(inner).await
    }

    async fn locate(&self, inner: &mut Inner, cwd: &Path) -> Result<Option<Repository>, String> {
        if let Some(found) = inner.repositories.get(cwd) {
            return Ok(Some(found.clone()));
        }
        let Some(git) = self.env.git.clone() else {
            return Ok(None);
        };
        let scratch = self.git_scratch_dir(inner).await?;
        let Some(workspace) = locate_git_workspace(&git, cwd, &scratch).await? else {
            return Ok(None);
        };
        let repository = Repository { git, workspace };
        inner
            .repositories
            .insert(cwd.to_path_buf(), repository.clone());
        Ok(Some(repository))
    }

    async fn read_side(&self, source: &ContentSource) -> Result<SideText, String> {
        match source {
            ContentSource::Absent => Ok(SideText::Missing),
            ContentSource::File(path) => {
                let text = tokio::fs::read_to_string(path)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(SideText::Text(text))
            }
            ContentSource::Snapshot {
                repository,
                tree,
                path,
            } => {
                let blob = tree_blob(&repository.git, &repository.workspace, tree, path).await?;
                let Some(blob) = blob else {
                    return Ok(SideText::Missing);
                };
                if blob.size > self.env.config.max_file_bytes {
                    return Ok(SideText::Oversized);
                }
                let text = blob_text(
                    &repository.git,
                    &repository.workspace,
                    &blob.oid,
                    self.env.config.max_file_bytes as usize,
                )
                .await?;
                Ok(SideText::Text(text))
            }
        }
    }

    async fn record(&self, inner: &mut Inner) -> Result<(), String> {
        let Some(paths) = inner.state.paths.clone() else {
            return Ok(());
        };
        if matches!(inner.state.baseline, Baseline::Failed) || inner.state.last_tool_result_seq < 0
        {
            return Ok(());
        }
        inner.state.attempted_after_seq = inner.state.last_tool_result_seq;
        let baseline = inner.state.baseline.clone();
        let root = match &baseline {
            Baseline::Ready { repository, .. } => repository.workspace.root.clone(),
            _ => paths.cwd.clone(),
        };
        let mut listed: HashMap<PathBuf, Listed> = HashMap::new();
        let mut snapshot = None;
        if let Baseline::Ready { repository, tree } = &baseline {
            let after = snapshot_tree(&repository.git, &repository.workspace).await?;
            snapshot = Some(SnapshotIds {
                before: tree.clone(),
                after: after.clone(),
            });
            for entry in diff_trees(&repository.git, &repository.workspace, tree, &after).await? {
                let absolute = root.join(&entry.path);
                listed.insert(
                    absolute.clone(),
                    Listed {
                        file: changed_file(
                            &paths,
                            &root,
                            &absolute,
                            entry.added,
                            entry.deleted,
                            entry.binary,
                            false,
                        ),
                        sources: if entry.binary {
                            FileSources::Refusal("binary")
                        } else {
                            FileSources::Sides {
                                before: ContentSource::Snapshot {
                                    repository: repository.clone(),
                                    tree: tree.clone(),
                                    path: entry
                                        .old_path
                                        .clone()
                                        .unwrap_or_else(|| entry.path.clone()),
                                },
                                after: ContentSource::Snapshot {
                                    repository: repository.clone(),
                                    tree: after.clone(),
                                    path: entry.path.clone(),
                                },
                            }
                        },
                    },
                );
            }
        }
        let captured: Vec<PathBuf> = inner
            .state
            .captures
            .keys()
            .filter(|absolute| !listed.contains_key(*absolute))
            .cloned()
            .collect();
        let mut in_workspace: Vec<PathBuf> = captured
            .iter()
            .filter(|absolute| is_inside(&root, absolute))
            .cloned()
            .collect();
        if let Baseline::Ready { repository, .. } = &baseline
            && !in_workspace.is_empty()
        {
            let gitlinks = gitlink_paths(&repository.git, &repository.workspace).await?;
            in_workspace.retain(|absolute| {
                !gitlinks
                    .iter()
                    .any(|link| is_inside(&root.join(link), absolute))
            });
        }
        let uncovered: HashSet<String> = if matches!(baseline, Baseline::None) {
            in_workspace
                .iter()
                .map(|absolute| work_tree_path(&root, absolute))
                .collect()
        } else if let Baseline::Ready { repository, .. } = &baseline {
            let paths: Vec<String> = in_workspace
                .iter()
                .map(|absolute| work_tree_path(&root, absolute))
                .collect();
            ignored_paths(&repository.git, &repository.workspace, &paths).await?
        } else {
            HashSet::new()
        };
        let scratch = self.scratch_dir(inner).await?;
        for absolute in captured {
            let uncovered_here = if is_inside(&root, &absolute) {
                uncovered.contains(&work_tree_path(&root, &absolute))
            } else {
                !is_temporary_path(&absolute, &paths.temporary_roots)
            };
            if !uncovered_here {
                continue;
            }
            let before = inner
                .state
                .captures
                .get(&absolute)
                .cloned()
                .unwrap_or(Capture::Absent);
            let Some(after) = capture_file(
                &absolute,
                &scratch.join("captures"),
                self.env.config.max_file_bytes,
            )
            .await?
            else {
                continue;
            };
            if same_capture(&before, &after) {
                continue;
            }
            listed.insert(
                absolute.clone(),
                self.compared(&paths, &root, &absolute, &before, &after)
                    .await?,
            );
        }
        let mut sorted: Vec<Listed> = listed.into_values().collect();
        sorted.sort_by(|a, b| a.file.display.cmp(&b.file.display));
        if sorted.is_empty() && inner.state.recorded_after_seq < 0 {
            return Ok(());
        }
        self.session
            .append(SessionEvent::WorkspaceChanges {
                turn: inner.state.turn,
            })
            .await
            .map_err(|error| error.to_string())?;
        let seq = self
            .session
            .replay()
            .await
            .map_err(|error| error.to_string())?
            .len()
            .saturating_sub(1) as u64;
        let kept: Vec<Listed> = sorted
            .iter()
            .take(self.env.config.max_files)
            .cloned()
            .collect();
        inner.records.insert(
            seq,
            TurnRecord {
                summary: WorkspaceChangesSummary {
                    turn: inner.state.turn,
                    cwd: inner.state.cwd.clone(),
                    files: kept.iter().map(|entry| entry.file.clone()).collect(),
                    total: sorted.len(),
                    added: sorted.iter().map(|entry| entry.file.added).sum(),
                    deleted: sorted.iter().map(|entry| entry.file.deleted).sum(),
                    snapshot,
                },
                sources: kept.into_iter().map(|entry| entry.sources).collect(),
            },
        );
        inner.state.recorded_after_seq = seq as i64;
        Ok(())
    }

    async fn compared(
        &self,
        paths: &Paths,
        root: &Path,
        absolute: &Path,
        before: &Capture,
        after: &Capture,
    ) -> Result<Listed, String> {
        if matches!(before, Capture::Oversized) || matches!(after, Capture::Oversized) {
            return Ok(Listed {
                file: changed_file(paths, root, absolute, 0, 0, false, true),
                sources: FileSources::Refusal("oversized"),
            });
        }
        if is_binary(before) || is_binary(after) {
            return Ok(Listed {
                file: changed_file(paths, root, absolute, 0, 0, true, false),
                sources: FileSources::Refusal("binary"),
            });
        }
        let before_text = capture_text(before).await?;
        let after_text = capture_text(after).await?;
        let comparison = compare_text(
            before_text.as_deref(),
            after_text.as_deref(),
            self.env.config.diff_timeout_ms,
        );
        Ok(Listed {
            file: changed_file(
                paths,
                root,
                absolute,
                comparison.added,
                comparison.deleted,
                false,
                false,
            ),
            sources: FileSources::Sides {
                before: capture_source(before),
                after: capture_source(after),
            },
        })
    }
}

#[derive(Clone)]
struct Listed {
    file: WorkspaceChangedFile,
    sources: FileSources,
}

enum SideText {
    Missing,
    Oversized,
    Text(String),
}

impl SideText {
    fn into_option(self) -> Option<String> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
}

fn capture_source(capture: &Capture) -> ContentSource {
    match capture {
        Capture::Absent | Capture::Oversized => ContentSource::Absent,
        Capture::File { file, .. } => ContentSource::File(file.clone()),
    }
}

async fn capture_text(capture: &Capture) -> Result<Option<String>, String> {
    match capture {
        Capture::File { file, .. } => tokio::fs::read_to_string(file)
            .await
            .map(Some)
            .map_err(|error| error.to_string()),
        _ => Ok(None),
    }
}

fn work_tree_path(root: &Path, absolute: &Path) -> String {
    to_posix(
        &absolute
            .strip_prefix(root)
            .unwrap_or(absolute)
            .to_string_lossy(),
    )
}

fn changed_file(
    paths: &Paths,
    root: &Path,
    absolute: &Path,
    added: u64,
    deleted: u64,
    binary: bool,
    oversized: bool,
) -> WorkspaceChangedFile {
    WorkspaceChangedFile {
        path: durable_path_of(absolute, &paths.cwd),
        display: display_path_of(absolute, &paths.cwd, root, &paths.home),
        added,
        deleted,
        binary: binary.then_some(true),
        oversized: oversized.then_some(true),
    }
}

fn dirs_home() -> PathBuf {
    if crate::e2b::host::e2b_active() {
        return PathBuf::from("/home/user");
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Shared Host service over live recorders.
#[derive(Default)]
pub struct WorkspaceChangesService {
    recorders: Mutex<HashMap<String, Arc<TurnRecorder>>>,
}

impl WorkspaceChangesService {
    /// Empty service.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Recorder for `session_id`, creating one when needed.
    pub async fn recorder_for(
        &self,
        session_id: &str,
        session: Arc<dyn Session>,
        cwd: String,
        env: RecorderEnvironment,
    ) -> Arc<TurnRecorder> {
        let mut recorders = self.recorders.lock().await;
        if let Some(existing) = recorders.get(session_id) {
            return Arc::clone(existing);
        }
        let recorder = Arc::new(TurnRecorder::new(session, cwd, env));
        recorders.insert(session_id.to_owned(), Arc::clone(&recorder));
        recorder
    }

    /// Live recorder, if any.
    pub async fn recorder(&self, session_id: &str) -> Option<Arc<TurnRecorder>> {
        self.recorders.lock().await.get(session_id).cloned()
    }

    /// Drop one Session's recorder.
    pub async fn dispose_session(&self, session_id: &str) {
        if let Some(recorder) = self.recorders.lock().await.remove(session_id) {
            recorder.dispose().await;
        }
    }

    /// Summary announced by `seq`.
    pub async fn summary(&self, session_id: &str, seq: u64) -> Option<WorkspaceChangesSummary> {
        self.recorder(session_id).await?.summary(seq).await
    }

    /// Comparison of one listed file.
    pub async fn diff(
        &self,
        session_id: &str,
        seq: u64,
        index: usize,
    ) -> Result<Option<WorkspaceFileDiff>, String> {
        let Some(recorder) = self.recorder(session_id).await else {
            return Ok(None);
        };
        recorder.diff(seq, index).await
    }
}
