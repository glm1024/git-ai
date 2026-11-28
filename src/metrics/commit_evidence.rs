//! Bind an unfinished edit to the immutable Git commit which overtook it.
//! The checkpoint outbox and the commit outbox have separate lifetimes.
use super::db::MetricsDatabase;
use super::deferred_checkpoint_jobs::{
    DeferredCheckpointJobSpec, normalize_repo_relative_scope_path, repository_identity,
};
use super::deferred_commit_jobs::{self, DeferredCommitMetricJobSpec, DeferredCommitMetricKind};
use crate::authorship::authorship_log::{LineRange, SessionRecord};
use crate::authorship::authorship_log_serialization::{
    AttestationEntry, AuthorshipLog, generate_session_id,
};
use crate::authorship::imara_diff_utils::{DiffOp, capture_diff_slices};
use crate::authorship::working_log::AgentId;
use crate::commands::checkpoint_agent::orchestrator::CheckpointRequest;
use crate::error::GitAiError;
use crate::git::repository::{Repository, discover_repository_in_path_no_git_exec};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

pub(super) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS open_bash_snapshots(
 worktree TEXT NOT NULL, session TEXT NOT NULL, call TEXT NOT NULL, snapshot TEXT NOT NULL, created INTEGER NOT NULL,
 PRIMARY KEY(worktree,session,call));
CREATE TABLE IF NOT EXISTS commit_edit_calls(
 pre TEXT PRIMARY KEY, repo TEXT NOT NULL, worktree TEXT NOT NULL, base TEXT NOT NULL,
 wildcard INTEGER NOT NULL, before_json TEXT NOT NULL, paths_json TEXT NOT NULL,
 post TEXT, post_base TEXT, after_json TEXT, agent_json TEXT, retired INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS open_edit_worktree ON commit_edit_calls(worktree) WHERE post IS NULL;
CREATE INDEX IF NOT EXISTS commit_edit_base ON commit_edit_calls(repo,worktree,base);
CREATE TABLE IF NOT EXISTS edit_git_transitions(
 pre TEXT NOT NULL, old_sha TEXT NOT NULL, new_sha TEXT NOT NULL, PRIMARY KEY(pre,old_sha,new_sha));
CREATE INDEX IF NOT EXISTS edit_git_transition_tip ON edit_git_transitions(new_sha,pre);
CREATE TRIGGER IF NOT EXISTS clear_edit_transitions AFTER DELETE ON commit_edit_calls BEGIN
 DELETE FROM edit_git_transitions WHERE pre=OLD.pre;
END;
CREATE TABLE IF NOT EXISTS pending_edit_commits(
 repo TEXT NOT NULL, sha TEXT NOT NULL, spec TEXT NOT NULL, replaced TEXT, branch TEXT,
 state TEXT NOT NULL DEFAULT 'waiting', retry_at INTEGER NOT NULL DEFAULT 0,
 lease TEXT, detail TEXT, PRIMARY KEY(repo,sha));
CREATE INDEX IF NOT EXISTS pending_edit_due ON pending_edit_commits(state,retry_at);
CREATE TABLE IF NOT EXISTS commit_edit_dependencies(
 repo TEXT NOT NULL, sha TEXT NOT NULL, pre TEXT NOT NULL, PRIMARY KEY(repo,sha,pre));
CREATE INDEX IF NOT EXISTS commit_edit_dep_call ON commit_edit_dependencies(pre);
CREATE INDEX IF NOT EXISTS commit_edit_by_post ON commit_edit_calls(post) WHERE post IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS compact_finished_edit_evidence AFTER UPDATE OF state ON deferred_checkpoint_jobs
WHEN NEW.state='done' AND NEW.phase IN ('post','failed') BEGIN
 DELETE FROM commit_edit_calls WHERE post=NEW.job_key AND post_base=base
 AND NOT EXISTS(SELECT 1 FROM commit_edit_dependencies d WHERE d.pre=commit_edit_calls.pre);
END;
"#;

pub(super) const GAP_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS helper_write_proofs(
 pre TEXT PRIMARY KEY, script TEXT NOT NULL, expected TEXT NOT NULL, rejected INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS clear_helper_proof AFTER DELETE ON deferred_checkpoint_jobs BEGIN
 DELETE FROM helper_write_proofs WHERE pre=OLD.job_key;
END;
CREATE TABLE IF NOT EXISTS uncollected_edit_paths(
 repo TEXT NOT NULL, worktree TEXT NOT NULL, base TEXT NOT NULL, path TEXT NOT NULL,
 PRIMARY KEY(repo,worktree,base,path)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS commit_uncollected_paths(
 repo TEXT NOT NULL, sha TEXT NOT NULL, path TEXT NOT NULL,
 PRIMARY KEY(repo,sha,path)) WITHOUT ROWID;
"#;

pub(super) fn record_gap(
    tx: &Transaction<'_>,
    spec: &DeferredCheckpointJobSpec,
) -> Result<(), GitAiError> {
    use super::deferred_checkpoint_jobs::DeferredCheckpointPathScope;
    let paths = match serde_json::from_str(&spec.path_scope_json)? {
        DeferredCheckpointPathScope::Files { paths } => paths,
        DeferredCheckpointPathScope::BashWildcard => vec![String::new()],
    };
    let worktree = worktree_key(Path::new(&spec.repository_workdir));
    let mut stmt =
        tx.prepare_cached("INSERT OR IGNORE INTO uncollected_edit_paths VALUES(?,?,?,?)")?;
    for path in paths {
        stmt.execute(params![
            spec.repo_identity,
            worktree,
            spec.ordering_base.as_deref().unwrap_or(""),
            path.nfc().collect::<String>()
        ])?;
    }
    Ok(())
}

pub(crate) static READY: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub(super) fn notify_completion(db: &Connection, key: &str) -> Result<(), GitAiError> {
    let linked = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM commit_edit_calls c JOIN commit_edit_dependencies d ON c.pre=d.pre WHERE c.post=?)",
        [key], |r|r.get::<_,bool>(0),
    )?;
    if linked {
        READY.notify_one();
    }
    Ok(())
}

fn with_db<T>(f: impl FnOnce(&mut Connection) -> Result<T, GitAiError>) -> Result<T, GitAiError> {
    let db = MetricsDatabase::global()?;
    let mut guard = db
        .lock()
        .map_err(|_| GitAiError::Generic("commit evidence database lock poisoned".into()))?;
    f(guard.deferred_jobs_connection())
}
pub(crate) fn save_bash_snapshot(
    worktree: &str,
    session: &str,
    call: &str,
    snapshot: &crate::commands::checkpoint_agent::bash_tool::StatSnapshot,
) -> Result<(), GitAiError> {
    let data = serde_json::to_string(snapshot)?;
    if data.len() > 64 * 1024 * 1024 {
        return Err(GitAiError::EvidenceError(
            "Bash file snapshot exceeds 64 MiB".into(),
        ));
    }
    let previous: Option<String> = with_db(|db| {
        let inserted = db.execute(
            "INSERT OR IGNORE INTO open_bash_snapshots VALUES(?,?,?,?,unixepoch())",
            params![worktree, session, call, data],
        )?;
        if inserted == 1 {
            return Ok(None);
        }
        Ok(Some(db.query_row(
            "SELECT snapshot FROM open_bash_snapshots WHERE worktree=? AND session=? AND call=?",
            params![worktree, session, call],
            |r| r.get(0),
        )?))
    })?;
    // Hash map serialization order can differ across processes on a retry.
    if let Some(previous) = previous
        && serde_json::from_str::<serde_json::Value>(&previous)?
            != serde_json::from_str::<serde_json::Value>(&data)?
    {
        return Err(GitAiError::EvidenceError(
            "Bash call already has a different frozen pre snapshot".into(),
        ));
    }
    Ok(())
}

pub(crate) fn retire_call(
    worktree: &str,
    integration: &str,
    session: &str,
    call: &str,
) -> Result<(), GitAiError> {
    with_db(|db| {
        let tx = db.transaction()?;
        let retired=tx.execute("UPDATE commit_edit_calls AS c SET retired=1 WHERE worktree=? AND retired=0 AND post IS NULL AND EXISTS
         (SELECT 1 FROM deferred_checkpoint_jobs p WHERE p.job_key=c.pre AND p.external_session_id=? AND p.external_tool_use_id=? AND p.integration=?)",
          params![worktree,session,call,integration])?;
        tx.execute(
            "DELETE FROM open_bash_snapshots WHERE worktree=? AND session=? AND call=?",
            params![worktree, session, call],
        )?;
        tx.commit()?;
        if retired > 0 {
            READY.notify_one();
        }
        Ok(())
    })
}

pub(crate) fn restore_bash_snapshot(
    worktree: &str,
    session: &str,
    call: &str,
) -> Result<Option<crate::commands::checkpoint_agent::bash_tool::StatSnapshot>, GitAiError> {
    let raw: Option<String> = with_db(|db| {
        Ok(db.query_row("SELECT snapshot FROM open_bash_snapshots b WHERE worktree=? AND session=? AND call=?
      AND EXISTS(SELECT 1 FROM deferred_checkpoint_jobs p JOIN commit_edit_calls c ON c.pre=p.job_key WHERE
      c.worktree=b.worktree AND p.external_session_id=b.session AND p.external_tool_use_id=b.call AND c.post IS NULL
      AND p.state='done' AND p.working_log_applied=1 AND p.terminal_resolution='normal')",params![worktree,session,call],|r|r.get(0)).optional()?)
    })?;
    raw.map(|r| serde_json::from_str(&r).map_err(GitAiError::from))
        .transpose()
}

type Snapshot = BTreeMap<String, String>;

fn worktree_key(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub(super) struct CallSnapshot {
    worktree: String,
    payload: String,
    paths: String,
    wildcard: bool,
    agent: String,
    helper_digest: Option<String>,
    helper_result: Option<String>,
    helper_script: Option<String>,
    captured_digest: Option<String>,
    captured_in_base: bool,
}

// Only examine the single file of a conflicting/reconstructed helper post.
// Bound historical reads: that file may have been much larger in Git.
fn captured_in_git(worktree: &Path, base: &str, path: &str, text: &str) -> bool {
    let read = || -> Option<Vec<u8>> {
        let repo = discover_repository_in_path_no_git_exec(worktree).ok()?;
        let mut args = repo.global_args_for_exec();
        args.extend(["cat-file".into(), "-s".into(), format!("{base}:{path}")]);
        let output = crate::git::repository::exec_git(&args).ok()?;
        let size = std::str::from_utf8(&output.stdout)
            .ok()?
            .trim()
            .parse::<usize>()
            .ok()?;
        if size > text.len() {
            return None;
        }
        repo.get_file_content(path, base).ok()
    };
    read().is_some_and(|blob| {
        blob == text.as_bytes()
            || (text.contains("\r\n") && blob == text.replace("\r\n", "\n").as_bytes())
    })
}

pub(super) fn freeze_call(
    spec: &DeferredCheckpointJobSpec,
    request: &CheckpointRequest,
) -> Result<Option<CallSnapshot>, GitAiError> {
    if !matches!(spec.phase.as_str(), "pre" | "post" | "failed") {
        return Ok(None);
    }
    let worktree = Path::new(&spec.repository_workdir);
    let mut files = BTreeMap::new();
    for file in &request.files {
        if let Some(content) = &file.content {
            let path = normalize_repo_relative_scope_path(worktree, &file.path)?;
            files.insert(path.nfc().collect::<String>(), content.as_str());
        }
    }
    let helper_digest = request.metadata.get("helper_content_sha256").cloned();
    let helper_script = request.metadata.get("helper_script_sha256").cloned();
    let captured_digest = if helper_script.is_some() && files.len() == 1 {
        use sha2::{Digest, Sha256};
        files
            .values()
            .next()
            .map(|text| format!("{:x}", Sha256::digest(text.as_bytes())))
    } else {
        None
    };
    let captured_in_base = if spec.phase == "post"
        && helper_script.is_some()
        && (request.metadata.get("helper_result_sha256") != captured_digest.as_ref()
            || helper_script.as_deref() == Some("unverified"))
        && let Some(base) = spec.ordering_base.as_deref()
        && let Some((path, text)) = files.first_key_value()
    {
        captured_in_git(worktree, base, path, text)
    } else {
        false
    };
    Ok(Some(CallSnapshot {
        captured_in_base,
        helper_digest,
        captured_digest,
        helper_script,
        helper_result: request.metadata.get("helper_result_sha256").cloned(),
        worktree: worktree_key(worktree),
        payload: serde_json::to_string(&files)?,
        paths: serde_json::to_string(&files.keys().collect::<Vec<_>>())?,
        wildcard: request
            .metadata
            .get("edit_kind")
            .is_some_and(|k| k == "bash"),
        agent: serde_json::to_string(&request.agent_id)?,
    }))
}

/// Compare the frozen checkpoint bytes, not a second read of the working tree.
/// A rejected post cannot become valid through a retry with newer file contents.
pub(super) fn verify_helper(
    tx: &Transaction<'_>,
    spec: &DeferredCheckpointJobSpec,
    call: &CallSnapshot,
) -> Result<bool, GitAiError> {
    if spec.phase == "pre" {
        let Some(script) = &call.helper_script else {
            return Ok(true);
        };
        let (Some(before), Some(expected)) = (&call.helper_digest, &call.helper_result) else {
            record_gap(tx, spec)?;
            return Ok(false);
        };
        if call.captured_digest.as_ref() != Some(before) {
            record_gap(tx, spec)?;
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO helper_write_proofs(pre,script,expected) VALUES(?,?,?)",
            params![spec.job_key, script, expected],
        )?;
        return Ok(true);
    }
    if spec.phase != "post" {
        return Ok(true);
    }
    let pre = super::deferred_checkpoint_jobs::stable_job_key(
        &spec.repo_identity,
        &spec.integration,
        &spec.external_session_id,
        &spec.external_tool_use_id,
        "pre",
    );
    let proof: Option<(String, String, bool)> = tx
        .query_row(
            "SELECT script,expected,rejected FROM helper_write_proofs WHERE pre=?",
            [&pre],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((script, expected, rejected)) = proof else {
        if call.helper_script.is_some() {
            record_gap(tx, spec)?;
            return Ok(false);
        }
        return Ok(true);
    };
    if rejected {
        return Err(GitAiError::EvidenceError(
            "helper capture already closed as incomplete".into(),
        ));
    }
    if call.helper_script.as_ref() == Some(&script)
        && call.captured_digest.as_ref() == Some(&expected)
    {
        tx.execute("DELETE FROM helper_write_proofs WHERE pre=?", [&pre])?;
        return Ok(true);
    }
    tx.execute(
        "UPDATE helper_write_proofs SET rejected=1 WHERE pre=?",
        [&pre],
    )?;
    tx.execute("UPDATE commit_edit_calls SET retired=1 WHERE pre=?", [&pre])?;
    tx.execute("UPDATE pending_edit_commits SET state='missing',lease=NULL,detail='checkpoint collection incomplete' WHERE (repo,sha) IN
        (SELECT repo,sha FROM commit_edit_dependencies WHERE pre=?) AND state!='done'",[&pre])?;
    tx.execute("INSERT OR IGNORE INTO commit_uncollected_paths SELECT d.repo,d.sha,p.value FROM commit_edit_dependencies d
        JOIN commit_edit_calls c ON c.pre=d.pre,json_each(c.paths_json) p WHERE d.pre=?",[&pre])?;
    // The commit actor may be ahead of or behind the tool callback. Place
    // the gap at the last observed transition(s), or at the original pre.
    // Once the entire captured change is in Git, later edits start clean.
    tx.execute("WITH tips(base) AS (
        SELECT base FROM commit_edit_calls WHERE pre=?1 AND NOT EXISTS(SELECT 1 FROM edit_git_transitions WHERE pre=?1)
        UNION SELECT t.new_sha FROM edit_git_transitions t WHERE t.pre=?1 AND NOT EXISTS
          (SELECT 1 FROM edit_git_transitions n WHERE n.pre=t.pre AND n.old_sha=t.new_sha))
        INSERT OR IGNORE INTO uncollected_edit_paths
        SELECT c.repo,c.worktree,t.base,p.value FROM commit_edit_calls c,tips t,json_each(c.paths_json) p
        WHERE c.pre=?1 AND NOT(t.base IS ?2 AND ?3)",params![pre,spec.ordering_base,call.captured_in_base])?;
    Ok(false)
}

pub(super) fn record_call(
    tx: &Transaction<'_>,
    spec: &DeferredCheckpointJobSpec,
    frozen: &CallSnapshot,
    now: u64,
) -> Result<(), GitAiError> {
    let base = &spec.ordering_base;
    if spec.phase == "pre" {
        tx.execute("INSERT INTO commit_edit_calls(pre,repo,worktree,base,wildcard,before_json,paths_json,created)
          VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",params![spec.job_key,spec.repo_identity,frozen.worktree,base,frozen.wildcard,frozen.payload,frozen.paths,now])?;
    } else {
        let pre = super::deferred_checkpoint_jobs::stable_job_key(
            &spec.repo_identity,
            &spec.integration,
            &spec.external_session_id,
            &spec.external_tool_use_id,
            "pre",
        );
        tx.execute("UPDATE commit_edit_calls SET post=?,post_base=?,after_json=?,agent_json=? WHERE worktree=? AND pre=?",
          params![spec.job_key,base,frozen.payload,frozen.agent,frozen.worktree,pre])?;
    }
    if spec.phase != "pre" && frozen.wildcard {
        tx.execute(
            "DELETE FROM open_bash_snapshots WHERE worktree=? AND session=? AND call=?",
            params![
                frozen.worktree,
                spec.external_session_id,
                spec.external_tool_use_id
            ],
        )?;
    }
    if spec.phase == "post" {
        tx.execute("UPDATE pending_edit_commits SET state='waiting',retry_at=0,detail=NULL WHERE state='missing'
          AND detail='edit evidence unavailable' AND (repo,sha) IN
          (SELECT d.repo,d.sha FROM commit_edit_dependencies d JOIN commit_edit_calls c ON c.pre=d.pre WHERE c.post=?)",[&spec.job_key])?;
    }
    Ok(())
}

struct Candidate {
    pre: String,
    wildcard: bool,
    paths: String,
    inherited: bool,
}

pub(crate) struct ObservedCommit<'a> {
    pub base: &'a str,
    pub sha: &'a str,
    pub parent: &'a str,
    pub author: &'a str,
    pub branch: Option<&'a str>,
    pub seed_note: &'a str,
    pub replaced: Option<&'a str>,
    pub source: Option<&'a str>,
    pub first_ts: Option<u64>,
    pub merge: bool,
}

// NUL-delimited path lists keep unusual file names intact. Disable rename
// collapsing for gaps so a removed source path also participates in the match.
fn git_paths(repo: &Repository, args: &[&str]) -> Result<HashSet<String>, GitAiError> {
    use crate::git::repository::{InternalGitProfile, exec_git_with_profile};
    let mut command = repo.global_args_for_exec();
    command.extend(args.iter().map(|s| s.to_string()));
    let profile = if args.first() == Some(&"diff") {
        InternalGitProfile::RawDiffParse
    } else {
        InternalGitProfile::General
    };
    let output = exec_git_with_profile(&command, profile)?;
    Ok(output
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .filter_map(|p| std::str::from_utf8(p).ok())
        .map(|p| p.nfc().collect())
        .collect())
}

/// The common completed-before-commit case only needs an indexed lookup.
/// Git tree work runs on the commit side-effect worker, after ingress.
pub(crate) fn hold_if_needed(
    repo: &Repository,
    observed: ObservedCommit<'_>,
) -> Result<bool, GitAiError> {
    let ObservedCommit {
        base,
        sha,
        parent,
        author,
        branch,
        seed_note,
        replaced,
        source,
        first_ts,
        merge,
    } = observed;
    let id = repository_identity(repo.common_dir());
    let worktree = worktree_key(&repo.workdir()?);
    let (existing, candidates, gaps, inherited_gaps) = with_db(|conn| {
        let existing: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_edit_commits WHERE repo=? AND sha=?)",
            params![id, sha],
            |r| r.get(0),
        )?;
        if existing {
            return Ok((true, vec![], vec![], vec![]));
        }
        let mut stmt=conn.prepare(
            "WITH candidates(pre) AS (
               SELECT pre FROM commit_edit_calls WHERE repo=?1 AND worktree=?2 AND base=?3
               UNION SELECT pre FROM edit_git_transitions WHERE new_sha=?3
             ) SELECT c.pre,c.wildcard,c.paths_json,0 FROM candidates x JOIN commit_edit_calls c ON c.pre=x.pre
             LEFT JOIN deferred_checkpoint_jobs p ON p.job_key=c.post
             WHERE repo=?1 AND worktree=?2 AND c.retired=0 AND (p.state IS NOT 'done' OR (c.post_base!=c.base AND c.post_base!=?3))
             UNION ALL SELECT c.pre,c.wildcard,c.paths_json,1 FROM commit_edit_dependencies d JOIN commit_edit_calls c ON c.pre=d.pre
             WHERE d.repo=?1 AND d.sha=?4 AND c.worktree=?2
               AND NOT EXISTS(SELECT 1 FROM helper_write_proofs h WHERE h.pre=c.pre AND h.rejected=1)")?;
        let rows = stmt
            .query_map(params![id, worktree, base, replaced], |r| {
                Ok(Candidate {
                    pre: r.get(0)?,
                    wildcard: r.get(1)?,
                    paths: r.get(2)?,
                    inherited: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let gaps=conn.prepare("SELECT path FROM uncollected_edit_paths WHERE repo=? AND worktree=? AND base IN (?,'')")?
            .query_map(params![id,worktree,base],|r| r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
        // A failed helper can no longer complete. Carry only the affected
        // paths into an amend, including dependencies registered while its
        // failure was being recorded. Removing the change clears the gap.
        let inherited = conn
            .prepare("SELECT path FROM commit_uncollected_paths WHERE repo=?1 AND sha=?2
                UNION SELECT p.value FROM commit_edit_dependencies d JOIN helper_write_proofs h ON h.pre=d.pre
                JOIN commit_edit_calls c ON c.pre=d.pre,json_each(c.paths_json) p
                WHERE d.repo=?1 AND d.sha=?2 AND h.rejected=1")?
            .query_map(params![id, replaced], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((false, rows, gaps, inherited))
    })?;
    if existing || (candidates.is_empty() && gaps.is_empty() && inherited_gaps.is_empty()) {
        return Ok(existing);
    }
    let base_tree = if base == "initial" {
        crate::authorship::diff_base::EMPTY_TREE_SHA
    } else {
        base
    };
    let touched = git_paths(
        repo,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            base_tree,
            sha,
            "--",
        ],
    )?;
    let mut keys = BTreeSet::new();
    for c in &candidates {
        if c.inherited
            || (!touched.is_empty() && c.wildcard)
            || serde_json::from_str::<Vec<String>>(&c.paths)?
                .iter()
                .any(|p| touched.contains(p))
        {
            keys.insert(c.pre.as_str());
        }
    }
    let mut missing = BTreeSet::new();
    let mut carry = BTreeSet::new();
    if !gaps.is_empty() {
        // Partial staging can leave more of the missed edit for the next commit.
        // Compare with the observed SHA, using a single batched Git invocation.
        let mut remaining = git_paths(
            repo,
            &["diff", "--no-renames", "--name-only", "-z", sha, "--"],
        )?;
        if gaps.iter().any(String::is_empty) {
            // New files outside the index are invisible to git diff.
            remaining.extend(git_paths(
                repo,
                &["ls-files", "--others", "--exclude-standard", "-z"],
            )?);
        }
        for p in &gaps {
            if p.is_empty() {
                missing.extend(touched.iter().cloned());
                carry.extend(remaining.iter().cloned());
                if touched.is_empty() {
                    carry.insert(String::new());
                }
            } else {
                if touched.contains(p) {
                    missing.insert(p.clone());
                }
                if !touched.contains(p) || remaining.contains(p) {
                    carry.insert(p.clone());
                }
            }
        }
    }
    if !inherited_gaps.is_empty() {
        let tree_base = if parent.is_empty() || parent == "initial" {
            crate::authorship::diff_base::EMPTY_TREE_SHA
        } else {
            parent
        };
        let resulting = git_paths(
            repo,
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                tree_base,
                sha,
                "--",
            ],
        )?;
        missing.extend(inherited_gaps.into_iter().filter(|p| resulting.contains(p)));
    }
    let spec = if keys.is_empty() && missing.is_empty() {
        None
    } else {
        let attrs =
            crate::authorship::post_commit::commit_metric_attrs(repo, sha, parent, author, branch);
        let kind = if merge {
            DeferredCommitMetricKind::MergeNovel
        } else {
            DeferredCommitMetricKind::SingleParent
        };
        let inherited_note = if let Some(old) = replaced {
            let frozen: Option<Option<String>> = with_db(|conn| {
                Ok(conn
                .query_row(
                    "SELECT CASE WHEN state!='done' THEN json_extract(spec,'$.authorship_note') END
                 FROM pending_edit_commits WHERE repo=? AND sha=?",
                    params![id, old],
                    |r| r.get(0),
                )
                .optional()?)
            })?;
            match frozen {
                Some(seed) => seed
                    .or_else(|| crate::git::notes_api::read_note(repo, old))
                    .map(|source| {
                        crate::authorship::rewrite::merge_pending_amend_source(
                            repo, old, sha, &source, seed_note,
                        )
                    })
                    .transpose()?,
                None => None,
            }
        } else {
            None
        };
        let spec = DeferredCommitMetricJobSpec::from_commit(
            repo,
            kind,
            sha,
            parent,
            author,
            inherited_note.as_deref().unwrap_or(seed_note),
            &crate::authorship::post_commit::snapshot_parent_authorship_note(repo, sha, parent),
            first_ts,
            &attrs,
            &crate::authorship::ignore::effective_ignore_patterns(repo, &[], &[]),
            source,
        )?;
        Some(serde_json::to_string(&spec)?)
    };
    with_db(|conn| {
        let tx = conn.transaction()?;
        for candidate in &candidates {
            tx.execute(
                "INSERT OR IGNORE INTO edit_git_transitions(pre,old_sha,new_sha)
              SELECT pre,?,? FROM commit_edit_calls WHERE pre=?",
                params![base, sha, candidate.pre],
            )?;
        }
        tx.execute("UPDATE pending_edit_commits SET state='waiting',detail=NULL,retry_at=0 WHERE repo=? AND state='missing' AND detail LIKE '%different Git history%' AND sha IN
          (SELECT d.sha FROM commit_edit_dependencies d JOIN edit_git_transitions t ON d.pre=t.pre WHERE t.new_sha=? AND d.repo=?)",params![id,sha,id])?;
        for p in &gaps {
            tx.execute("DELETE FROM uncollected_edit_paths WHERE repo=? AND worktree=? AND base IN (?,'') AND path=?",params![id,worktree,base,p])?;
        }
        for p in carry {
            tx.execute(
                "INSERT OR IGNORE INTO uncollected_edit_paths VALUES(?,?,?,?)",
                params![id, worktree, sha, p],
            )?;
        }
        let Some(spec) = spec else {
            tx.commit()?;
            return Ok(false);
        };
        tx.execute("INSERT OR IGNORE INTO pending_edit_commits(repo,sha,spec,replaced,branch) VALUES(?,?,?,?,?)",params![id,sha,spec,replaced,branch])?;
        if !missing.is_empty() {
            for p in missing {
                tx.execute(
                    "INSERT OR IGNORE INTO commit_uncollected_paths VALUES(?,?,?)",
                    params![id, sha, p],
                )?;
            }
            tx.execute("UPDATE pending_edit_commits SET state='missing',detail='checkpoint collection incomplete' WHERE repo=? AND sha=?",params![id,sha])?;
        }
        for key in keys {
            tx.execute(
                "INSERT OR IGNORE INTO commit_edit_dependencies VALUES(?,?,?)",
                params![id, sha, key],
            )?;
        }
        tx.commit()?;
        READY.notify_one();
        Ok(true)
    })
}

pub(crate) fn status(repo: &Repository, sha: &str) -> Result<Option<String>, GitAiError> {
    let id = repository_identity(repo.common_dir());
    with_db(|conn| {
        Ok(conn
            .query_row(
                "SELECT state FROM pending_edit_commits WHERE repo=? AND sha=? AND state!='done'",
                params![id, sha],
                |r| r.get(0),
            )
            .optional()?)
    })
}

struct Evidence {
    pre: String,
    post: String,
    base: String,
    post_base: String,
    wildcard: bool,
    before: Snapshot,
    after: Snapshot,
    agent: AgentId,
}
struct Job {
    id: String,
    sha: String,
    token: String,
    spec: String,
    replaced: Option<String>,
    branch: Option<String>,
}

fn claim() -> Result<Option<Job>, GitAiError> {
    with_db(|conn| {
        let tx = conn.transaction()?;
        let row=tx.query_row("SELECT j.repo,j.sha,j.spec,j.replaced,j.branch FROM pending_edit_commits j
            WHERE j.state IN ('waiting','working') AND j.retry_at<=unixepoch()
            AND NOT EXISTS(SELECT 1 FROM commit_edit_dependencies d LEFT JOIN commit_edit_calls c ON d.pre=c.pre
                LEFT JOIN deferred_checkpoint_jobs q ON q.job_key=c.post LEFT JOIN deferred_checkpoint_jobs p ON p.job_key=c.pre
                WHERE d.repo=j.repo AND d.sha=j.sha AND (p.state IS NOT 'done' OR p.working_log_applied!=1 OR p.terminal_resolution!='normal' OR q.state IS NOT 'done' OR q.phase!='post' OR q.terminal_resolution!='normal'))
            ORDER BY j.rowid LIMIT 1",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,Option<String>>(4)?))).optional()?;
        let Some((id, sha, spec, replaced, branch)) = row else {
            return Ok(None);
        };
        let token: String = tx.query_row("SELECT hex(randomblob(16))", [], |r| r.get(0))?;
        tx.execute("UPDATE pending_edit_commits SET state='working',lease=?,retry_at=unixepoch()+600 WHERE repo=? AND sha=?",params![token,id,sha])?;
        tx.commit()?;
        Ok(Some(Job {
            id,
            sha,
            token,
            spec,
            replaced,
            branch,
        }))
    })
}

fn load_calls(job: &Job) -> Result<Vec<Evidence>, GitAiError> {
    // Claim before decoding. A corrupt or oversized payload must not starve the next SHA.
    let rows = with_db(|db| {
        let bytes:i64=db.query_row("SELECT coalesce(sum(length(cast(c.before_json AS blob))+length(cast(c.after_json AS blob))),0)
            FROM commit_edit_dependencies d JOIN commit_edit_calls c ON c.pre=d.pre WHERE d.repo=? AND d.sha=?",params![job.id,job.sha],|r|r.get(0))?;
        if bytes > 128 * 1024 * 1024 {
            return Err(GitAiError::EvidenceError(
                "commit edit snapshots exceed the 128 MiB processing limit".into(),
            ));
        }
        let mut st=db.prepare("SELECT c.pre,c.base,c.wildcard,c.before_json,c.after_json,c.agent_json,c.post_base,c.post
            FROM commit_edit_dependencies d JOIN commit_edit_calls c ON d.pre=c.pre WHERE d.repo=? AND d.sha=? ORDER BY c.pre")?;
        Ok(st
            .query_map(params![job.id, job.sha], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?)
    })?;
    rows.into_iter()
        .map(
            |(pre, base, wildcard, before, after, agent, post_base, post)| {
                if [&pre, &post]
                    .iter()
                    .any(|key| key.len() != 64 || !key.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Err(GitAiError::EvidenceError(
                        "invalid frozen edit identity".into(),
                    ));
                }
                Ok(Evidence {
                    pre,
                    post,
                    base,
                    wildcard,
                    before: serde_json::from_str(&before)?,
                    after: serde_json::from_str(&after)?,
                    agent: serde_json::from_str(&agent)?,
                    post_base,
                })
            },
        )
        .collect()
}

// Return only committed line positions added during this call and present at
// tool completion. Ambiguous repeated text across differing snapshots is left unknown.
fn proven_lines(
    before: &str,
    after: &str,
    committed: &str,
    added: &[u32],
) -> Result<Vec<u32>, GitAiError> {
    let old: Vec<_> = before.lines().collect();
    let new: Vec<_> = after.lines().collect();
    let git: Vec<_> = committed.lines().collect();
    let mut changed = vec![true; new.len()];
    for op in capture_diff_slices(&old, &new) {
        if let DiffOp::Equal { new_index, len, .. } = op {
            changed[new_index..new_index + len].fill(false)
        }
    }
    if new == git {
        return Ok(added
            .iter()
            .copied()
            .filter(|n| {
                n.checked_sub(1)
                    .and_then(|i| changed.get(i as usize))
                    .copied()
                    == Some(true)
            })
            .collect());
    }
    let mut counts = HashMap::new();
    for &line in &new {
        counts.entry(line).or_insert((0usize, 0usize)).0 += 1
    }
    for &line in &git {
        counts.entry(line).or_insert((0, 0)).1 += 1
    }
    let changed_text: HashSet<_> = new
        .iter()
        .zip(&changed)
        .filter_map(|(&line, &edited)| edited.then_some(line))
        .collect();
    if added
        .iter()
        .filter_map(|n| n.checked_sub(1).and_then(|i| git.get(i as usize)))
        .any(|text| changed_text.contains(text) && counts[text] != (1, 1))
    {
        return Err(GitAiError::EvidenceError(
            "repeated text cannot identify a committed edit line".into(),
        ));
    }
    let mut lines = Vec::new();
    for op in capture_diff_slices(&new, &git) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for i in 0..len {
                let n = (new_index + i + 1) as u32;
                if changed[old_index + i]
                    && counts[git[new_index + i]] == (1, 1)
                    && added.binary_search(&n).is_ok()
                {
                    lines.push(n)
                }
            }
        }
    }
    Ok(lines)
}

fn finalize(job: &Job) -> Result<(), GitAiError> {
    let spec: DeferredCommitMetricJobSpec = serde_json::from_str(&job.spec)?;
    let calls = load_calls(job)?;
    let repo = discover_repository_in_path_no_git_exec(Path::new(&spec.repository_workdir))?;
    if repository_identity(repo.common_dir()) != job.id {
        return Err(GitAiError::EvidenceError(
            "commit worktree now belongs to another repository".into(),
        ));
    }
    for call in &calls {
        if call.post_base != job.sha
            && call.post_base != call.base
            && Some(&call.post_base) != job.replaced.as_ref()
        {
            // A reset/checkout can move the same worktree to an unrelated commit
            // with identical text. A recorded amend chain is a valid link.
            let linked = with_db(|db| {
                Ok(db.query_row("WITH RECURSIVE chain(sha) AS
              (VALUES(?1) UNION SELECT t.new_sha FROM edit_git_transitions t JOIN chain ON t.old_sha=chain.sha WHERE t.pre=?2)
              SELECT EXISTS(SELECT 1 FROM chain WHERE sha=?3)",params![job.sha,call.pre,call.post_base],|r|r.get::<_,bool>(0))?)
            })?;
            if !linked {
                return Err(GitAiError::EvidenceError(
                    "callback was observed on a different Git history".into(),
                ));
            }
        }
    }
    let mut note = AuthorshipLog::deserialize_from_string(&spec.authorship_note)
        .map_err(|e| GitAiError::EvidenceError(e.to_string()))?;
    let diff_base =
        crate::authorship::diff_base::single_commit_diff_base(&spec.parent_sha, &job.sha);
    let added: HashMap<String, _> = repo
        .diff_added_lines(&diff_base, &job.sha, None)?
        .into_iter()
        .map(|(path, lines)| (path.nfc().collect(), lines))
        .collect();
    let patterns: Vec<String> = serde_json::from_str(&spec.ignore_patterns_json)?;
    let ignore = crate::authorship::ignore::build_ignore_matcher(&patterns);
    let paths: HashSet<_> = calls
        .iter()
        .flat_map(|c| c.after.keys())
        .filter(|p| {
            added.contains_key(*p)
                && !crate::authorship::ignore::should_ignore_file_with_matcher(p, &ignore)
        })
        .cloned()
        .collect();
    let blobs = crate::authorship::virtual_attribution::committed_projection_contents(
        &repo,
        &job.sha,
        paths.iter().cloned(),
        &HashMap::new(),
    )?;
    let mut clean_bases = HashMap::new();
    for call in &calls {
        if call.wildcard && call.base != "initial" {
            let missing: Vec<_> = paths
                .iter()
                .filter(|p| call.after.contains_key(*p) && !call.before.contains_key(*p))
                .cloned()
                .collect();
            if !missing.is_empty() {
                clean_bases
                    .entry(call.base.clone())
                    .or_insert_with(BTreeSet::new)
                    .extend(missing);
            }
        }
    }
    // All file objects for each old tree are read in a single Git batch below.
    let requests: Vec<_> = clean_bases
        .into_iter()
        .flat_map(|(base, paths)| paths.into_iter().map(move |p| (base.clone(), p)))
        .collect();
    let clean = crate::git::repository::batch_read_paths_at_treeishes(&repo, &requests)?;
    let mut owners = BTreeMap::new();
    for (idx, call) in calls.iter().enumerate() {
        for (path, after) in &call.after {
            let Some(blob) = blobs.get(path) else {
                continue;
            };
            let before = match call.before.get(path) {
                Some(b) => b.as_str(),
                None if call.wildcard => clean
                    .get(&(call.base.clone(), path.clone()))
                    .map(String::as_str)
                    .unwrap_or(""),
                None => {
                    return Err(GitAiError::EvidenceError(
                        "edit target has no pre-call snapshot".into(),
                    ));
                }
            };
            for line in proven_lines(before, after, blob, &added[path])? {
                owners
                    .entry((path.clone(), line))
                    .and_modify(|owner| *owner = None)
                    .or_insert(Some(idx));
            }
        }
    }
    let mut ranges: BTreeMap<(&str, usize), Vec<u32>> = BTreeMap::new();
    for ((path, line), owner) in &owners {
        let Some(idx) = owner else {
            return Err(GitAiError::EvidenceError(
                "overlapping edit calls claim the same committed line".into(),
            ));
        };
        let file = note.get_or_create_file(path);
        if !file
            .entries
            .iter()
            .any(|e| e.line_ranges.iter().any(|r| r.contains(*line)))
        {
            ranges.entry((path, *idx)).or_default().push(*line);
        }
    }
    for ((path, idx), lines) in ranges {
        let call = &calls[idx];
        let session = generate_session_id(&call.agent.id, &call.agent.tool);
        let trace = format!(
            "{}{}",
            super::deferred_checkpoint_jobs::JOB_TRACE_PREFIX,
            call.post
        );
        let key = format!("{session}::{trace}");
        note.metadata
            .sessions
            .entry(session)
            .or_insert_with(|| SessionRecord {
                agent_id: call.agent.clone(),
                trace_models: Default::default(),
                human_author: Some(spec.human_author.clone()),
                custom_attributes: None,
            })
            .record_trace_model(&trace, &call.agent.model);
        note.get_or_create_file(path)
            .add_entry(AttestationEntry::new(
                key,
                LineRange::compress_lines(&lines),
            ));
    }
    let serialized = note
        .serialize_to_string()
        .map_err(|e| GitAiError::Generic(e.to_string()))?;
    let mut finalized = spec.clone();
    finalized.authorship_note = serialized.clone();
    let mut rewrite = Vec::new();
    if let Some(old) = &job.replaced
        && crate::authorship::rewrite::rewrite_metrics_enabled()
    {
        let mut commit = crate::authorship::rewrite::RewriteMetricCommit::new(
            &job.sha,
            vec![old.clone()],
            crate::authorship::rewrite::RewriteMetricOperation::Amend,
        )
        .with_parent_sha(&spec.parent_sha)
        .with_authorship_note(&serialized);
        commit.branch = job.branch.clone();
        for mut event in
            crate::daemon::rewrite_metrics::build_pending_amend_events(&repo, commit, &spec)?
        {
            event.timestamp = spec.event_ts;
            rewrite.push(serde_json::to_string(&event)?);
        }
    }
    crate::git::notes_api::write_note(&repo, &job.sha, &serialized)?;
    with_db(|conn| {
        let tx = conn.transaction()?;
        let changed=tx.execute("UPDATE pending_edit_commits SET state='done',spec='',lease=NULL,detail=NULL WHERE repo=? AND sha=? AND lease=?",params![job.id,job.sha,job.token])?;
        if changed == 1 {
            if job.replaced.is_none() {
                deferred_commit_jobs::enqueue_on_connection(&tx, &finalized, spec.event_ts as u64)?;
            } else {
                super::db::insert_event_jsons_in_transaction(&tx, &rewrite, None)?;
            }
            tx.execute(
                "DELETE FROM commit_edit_dependencies WHERE repo=? AND sha=?",
                params![job.id, job.sha],
            )?;
            for call in &calls {
                tx.execute(
                    "DELETE FROM commit_edit_calls WHERE pre=? AND post_base=? AND NOT EXISTS
                  (SELECT 1 FROM commit_edit_dependencies d WHERE d.pre=commit_edit_calls.pre)",
                    params![call.pre, job.sha],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    })
}

pub(crate) fn process_ready(limit: usize) {
    if let Err(error) = maintain() {
        tracing::warn!(%error,"commit evidence maintenance failed");
        return;
    }
    for _ in 0..limit {
        match claim() {
            Ok(Some(job)) => {
                if let Err(error) = finalize(&job) {
                    let state = if matches!(
                        error,
                        GitAiError::EvidenceError(_) | GitAiError::JsonError(_)
                    ) {
                        "missing"
                    } else {
                        "waiting"
                    };
                    let _ = with_db(|c| {
                        Ok(c.execute("UPDATE pending_edit_commits SET state=?,detail=?,lease=NULL,retry_at=unixepoch()+60 WHERE repo=? AND sha=? AND lease=?",params![state,error.to_string(),job.id,job.sha,job.token])?)
                    });
                    tracing::warn!(%error,commit=%job.sha,"could not finalize late edit evidence");
                }
            }
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error,"could not claim pending commit");
                return;
            }
        }
    }
    if limit > 0 {
        READY.notify_one();
    }
}

fn maintain() -> Result<(), GitAiError> {
    with_db(|c| {
        c.execute("DELETE FROM open_bash_snapshots WHERE rowid IN (SELECT b.rowid FROM open_bash_snapshots b WHERE created<unixepoch()-604800 AND NOT EXISTS
            (SELECT 1 FROM deferred_checkpoint_jobs p JOIN commit_edit_calls c ON c.pre=p.job_key JOIN commit_edit_dependencies d ON d.pre=c.pre
             WHERE c.worktree=b.worktree AND p.external_session_id=b.session AND p.external_tool_use_id=b.call) LIMIT 100)",[])?;
        // Keep evidence for parked commits. Failed/absent callbacks do not hold any other SHA.
        c.execute("UPDATE pending_edit_commits AS j SET state='missing',detail='edit evidence unavailable'
          WHERE state='waiting' AND EXISTS(SELECT 1 FROM commit_edit_dependencies d LEFT JOIN commit_edit_calls c ON c.pre=d.pre
          LEFT JOIN deferred_checkpoint_jobs p ON p.job_key=c.pre LEFT JOIN deferred_checkpoint_jobs q ON q.job_key=c.post
          WHERE d.repo=j.repo AND d.sha=j.sha AND (c.pre IS NULL OR c.retired=1 OR p.blocked_evidence=1 OR q.blocked_evidence=1 OR q.phase='failed'
          OR p.terminal_resolution!='normal' OR q.terminal_resolution!='normal' OR (q.job_key IS NULL AND c.created<unixepoch()-86400)))",[])?;
        c.execute("DELETE FROM commit_edit_calls WHERE pre IN (SELECT c.pre FROM commit_edit_calls c
            WHERE NOT EXISTS(SELECT 1 FROM commit_edit_dependencies d WHERE d.pre=c.pre) AND
            (c.retired=1 OR (c.base=c.post_base AND EXISTS(SELECT 1 FROM deferred_checkpoint_jobs q WHERE q.job_key=c.post AND q.state='done'))
              OR c.created<unixepoch()-604800) LIMIT 100)",[])?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::proven_lines;

    #[test]
    fn partial_commit_only_credits_lines_present_in_both_snapshots() {
        let lines = proven_lines(
            "human\n",
            "human\nfirst\nsecond\n",
            "human\nfirst\nother\n",
            &[1, 2, 3],
        )
        .unwrap();
        assert_eq!(lines, [2]);
    }

    #[test]
    fn ambiguous_repetition_in_a_partial_commit_needs_more_evidence() {
        assert!(
            proven_lines(
                "original\n",
                "original\nsame\nsame\n",
                "original\nsame\n",
                &[2]
            )
            .is_err()
        );
        assert!(
            proven_lines(
                "human\nhuman\n",
                "human\nhuman\nadded\n",
                "human\nhuman\n",
                &[1, 2]
            )
            .unwrap()
            .is_empty()
        );
    }
}
