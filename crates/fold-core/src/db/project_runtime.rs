//! Durable project pause state and coalesced project work admission.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::{FromRow, Sqlite, Transaction};

use crate::{Error, Result};

use super::jobs::{CreateJob, Job, JobPriority, JobResult, JobType};
use super::DbPool;

const PROJECT_PAUSED_REASON: &str = "project_paused";

/// A serialised lane of work owned by a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectWorkLane {
    Files,
    Commits,
}

impl ProjectWorkLane {
    fn as_str(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Commits => "commits",
        }
    }
}

/// The durable intent recorded when project work is requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeferredWorkIntent {
    pub lane: ProjectWorkLane,
    pub force: bool,
}

impl DeferredWorkIntent {
    pub fn file_changes() -> Self {
        Self {
            lane: ProjectWorkLane::Files,
            force: false,
        }
    }

    pub fn reindex(force: bool) -> Self {
        Self {
            lane: ProjectWorkLane::Files,
            force,
        }
    }

    pub fn sync_commits(force: bool) -> Self {
        Self {
            lane: ProjectWorkLane::Commits,
            force,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectDeferredWork {
    pub project_id: String,
    pub lane: ProjectWorkLane,
    pub generation: i64,
    pub force: bool,
    pub paused_until: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "admission", rename_all = "snake_case")]
pub enum ProjectWorkAdmission {
    Created(Job),
    AlreadyQueued(Job),
    Deferred(ProjectDeferredWork),
}

impl ProjectWorkAdmission {
    pub fn job(&self) -> Option<&Job> {
        match self {
            Self::Created(job) | Self::AlreadyQueued(job) => Some(job),
            Self::Deferred(_) => None,
        }
    }

    pub fn is_created(&self) -> bool {
        matches!(self, Self::Created(_))
    }

    pub fn is_deferred(&self) -> bool {
        matches!(self, Self::Deferred(_))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectPauseState {
    pub project_id: String,
    pub paused: bool,
    pub paused_at: Option<String>,
    pub paused_until: Option<String>,
    pub paused_by: Option<String>,
    pub pause_version: i64,
    pub deferred_files: bool,
    pub deferred_commits: bool,
    pub force_reindex_pending: bool,
    pub force_commit_sync_pending: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectResumeResult {
    pub state: ProjectPauseState,
    pub resumed_jobs: u64,
    pub queued_jobs: Vec<Job>,
}

/// Cooperative control observed by a running job at a safe boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobRunControl {
    Continue,
    ProjectPaused,
    Cancelled,
}

#[derive(Debug, Clone, FromRow)]
struct ProjectRuntimeRow {
    project_id: String,
    paused_at: Option<String>,
    paused_until: Option<String>,
    paused_by: Option<String>,
    pause_version: i64,
    file_generation: i64,
    file_completed_generation: i64,
    file_force_generation: i64,
    commit_generation: i64,
    commit_completed_generation: i64,
    commit_force_generation: i64,
    commit_limit: Option<i64>,
    commit_unbounded: i64,
}

impl ProjectRuntimeRow {
    fn is_paused(&self) -> bool {
        if self.paused_at.is_none() {
            return false;
        }
        match self.paused_until.as_deref() {
            None => true,
            Some(until) => DateTime::parse_from_rfc3339(until)
                .map(|until| until.with_timezone(&Utc) > Utc::now())
                .unwrap_or_else(|_| until > Utc::now().to_rfc3339().as_str()),
        }
    }

    fn generation(&self, lane: ProjectWorkLane) -> i64 {
        match lane {
            ProjectWorkLane::Files => self.file_generation,
            ProjectWorkLane::Commits => self.commit_generation,
        }
    }

    fn force_pending(&self, lane: ProjectWorkLane) -> bool {
        match lane {
            ProjectWorkLane::Files => self.file_force_generation > self.file_completed_generation,
            ProjectWorkLane::Commits => {
                self.commit_force_generation > self.commit_completed_generation
            }
        }
    }

    fn public_state(&self) -> ProjectPauseState {
        ProjectPauseState {
            project_id: self.project_id.clone(),
            paused: self.is_paused(),
            paused_at: self.paused_at.clone(),
            paused_until: self.paused_until.clone(),
            paused_by: self.paused_by.clone(),
            pause_version: self.pause_version,
            deferred_files: self.file_generation > self.file_completed_generation,
            deferred_commits: self.commit_generation > self.commit_completed_generation,
            force_reindex_pending: self.file_force_generation > self.file_completed_generation,
            force_commit_sync_pending: self.commit_force_generation
                > self.commit_completed_generation,
        }
    }
}

fn unpaused_state(project_id: &str) -> ProjectPauseState {
    ProjectPauseState {
        project_id: project_id.to_owned(),
        paused: false,
        paused_at: None,
        paused_until: None,
        paused_by: None,
        pause_version: 0,
        deferred_files: false,
        deferred_commits: false,
        force_reindex_pending: false,
        force_commit_sync_pending: false,
    }
}

fn validate_lane(job_type: JobType, lane: ProjectWorkLane) -> Result<()> {
    let valid = matches!(
        (job_type, lane),
        (
            JobType::IndexRepo | JobType::ReindexRepo,
            ProjectWorkLane::Files
        ) | (JobType::SyncCommits, ProjectWorkLane::Commits)
    );
    if valid {
        Ok(())
    } else {
        Err(Error::Validation(format!(
            "Job type '{}' cannot be admitted to the '{}' project work lane",
            job_type.as_str(),
            lane.as_str()
        )))
    }
}

async fn ensure_runtime_row(tx: &mut Transaction<'_, Sqlite>, project_id: &str) -> Result<()> {
    sqlx::query(
        r#"
        INSERT OR IGNORE INTO project_runtime_state (project_id)
        SELECT id FROM projects WHERE id = ?
        "#,
    )
    .bind(project_id)
    .execute(&mut **tx)
    .await?;

    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM project_runtime_state WHERE project_id = ?)",
    )
    .bind(project_id)
    .fetch_one(&mut **tx)
    .await?;
    if exists {
        Ok(())
    } else {
        Err(Error::NotFound(format!("Project not found: {project_id}")))
    }
}

async fn runtime_row_tx(
    tx: &mut Transaction<'_, Sqlite>,
    project_id: &str,
) -> Result<ProjectRuntimeRow> {
    sqlx::query_as::<_, ProjectRuntimeRow>(
        r#"
        SELECT project_id, paused_at, paused_until, paused_by, pause_version,
               file_generation, file_completed_generation, file_force_generation,
               commit_generation, commit_completed_generation, commit_force_generation,
               commit_limit, commit_unbounded
        FROM project_runtime_state
        WHERE project_id = ?
        "#,
    )
    .bind(project_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(Error::Database)
}

fn payload_object(payload: Option<Value>) -> Map<String, Value> {
    match payload {
        Some(Value::Object(object)) => object,
        _ => Map::new(),
    }
}

fn payload_from_job(job: &Job) -> Map<String, Value> {
    job.payload
        .as_deref()
        .and_then(|payload| serde_json::from_str::<Value>(payload).ok())
        .and_then(|payload| payload.as_object().cloned())
        .unwrap_or_default()
}

fn merge_string_array(target: &mut Map<String, Value>, incoming: &Map<String, Value>, key: &str) {
    let mut values = Vec::<String>::new();
    for source in [target.get(key), incoming.get(key)] {
        if let Some(items) = source.and_then(Value::as_array) {
            for item in items.iter().filter_map(Value::as_str) {
                if !values.iter().any(|existing| existing == item) {
                    values.push(item.to_owned());
                }
            }
        }
    }
    if !values.is_empty() {
        target.insert(key.to_owned(), json!(values));
    }
}

fn merge_payload(
    job: &Job,
    incoming: Map<String, Value>,
    lane: ProjectWorkLane,
    generation: i64,
    force: bool,
) -> Map<String, Value> {
    let mut merged = payload_from_job(job);
    if lane == ProjectWorkLane::Files && job.job_type == JobType::IndexRepo.as_str() {
        merge_string_array(&mut merged, &incoming, "files");
        merge_string_array(&mut merged, &incoming, "removed");
    }
    for (key, value) in incoming {
        if key != "files" && key != "removed" && key != "force" {
            merged.insert(key, value);
        }
    }
    let already_forced = merged
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    merged.insert("force".to_owned(), json!(force || already_forced));
    merged.insert("_work_lane".to_owned(), json!(lane.as_str()));
    merged.insert("_work_generation".to_owned(), json!(generation));
    merged
}

async fn active_job_tx(
    tx: &mut Transaction<'_, Sqlite>,
    project_id: &str,
    lane: ProjectWorkLane,
) -> Result<Option<Job>> {
    let type_predicate = match lane {
        ProjectWorkLane::Files => "type IN ('index_repo', 'reindex_repo')",
        ProjectWorkLane::Commits => "type = 'sync_commits'",
    };
    let sql = format!(
        r#"
        SELECT * FROM jobs
        WHERE project_id = ? AND {type_predicate}
          AND status IN ('pending', 'running', 'retry', 'paused')
        ORDER BY created_at ASC
        LIMIT 1
        "#
    );
    sqlx::query_as::<_, Job>(&sql)
        .bind(project_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(Error::Database)
}

async fn insert_job_tx(
    tx: &mut Transaction<'_, Sqlite>,
    input: &CreateJob,
    payload: Map<String, Value>,
) -> Result<Job> {
    let payload = serde_json::to_string(&Value::Object(payload))?;
    sqlx::query_as::<_, Job>(
        r#"
        INSERT INTO jobs
            (id, type, project_id, total_items, payload, priority, max_retries, scheduled_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?)
        RETURNING *
        "#,
    )
    .bind(&input.id)
    .bind(input.job_type.as_str())
    .bind(&input.project_id)
    .bind(input.total_items)
    .bind(payload)
    .bind(input.priority.unwrap_or(JobPriority::Normal).as_i32())
    .bind(input.max_retries.unwrap_or(3))
    .bind(&input.scheduled_at)
    .fetch_one(&mut **tx)
    .await
    .map_err(Error::Database)
}

async fn update_queued_job_tx(
    tx: &mut Transaction<'_, Sqlite>,
    job: &Job,
    job_type: JobType,
    payload: Map<String, Value>,
    total_items: Option<i32>,
) -> Result<Job> {
    let payload = serde_json::to_string(&Value::Object(payload))?;
    sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs
        SET type = ?, payload = ?, total_items = COALESCE(?, total_items)
        WHERE id = ? AND status IN ('pending', 'retry', 'paused')
        RETURNING *
        "#,
    )
    .bind(job_type.as_str())
    .bind(payload)
    .bind(total_items)
    .bind(&job.id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| Error::Conflict(format!("Job {} is no longer queued", job.id)))
}

async fn reset_commit_cursor_tx(tx: &mut Transaction<'_, Sqlite>, project_id: &str) -> Result<()> {
    sqlx::query(
        "UPDATE projects SET sync_cursor = NULL, updated_at = datetime('now') WHERE id = ?",
    )
    .bind(project_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Admit project work atomically, or record a coalesced deferred generation.
pub async fn admit_project_work(
    pool: &DbPool,
    input: CreateJob,
    intent: DeferredWorkIntent,
) -> Result<ProjectWorkAdmission> {
    validate_lane(input.job_type, intent.lane)?;
    let project_id = input
        .project_id
        .clone()
        .ok_or_else(|| Error::Validation("Project work requires a project ID".to_owned()))?;
    let incoming_payload = payload_object(input.payload.clone());
    let commit_limit = incoming_payload.get("limit").and_then(Value::as_i64);
    let commit_unbounded = intent.lane == ProjectWorkLane::Commits && commit_limit.is_none();

    let mut tx = pool.begin().await?;
    ensure_runtime_row(&mut tx, &project_id).await?;

    match intent.lane {
        ProjectWorkLane::Files => {
            sqlx::query(
                r#"
                UPDATE project_runtime_state
                SET file_generation = file_generation + 1,
                    file_force_generation = CASE WHEN ? THEN file_generation + 1
                                                 ELSE file_force_generation END,
                    updated_at = datetime('now')
                WHERE project_id = ?
                "#,
            )
            .bind(intent.force)
            .bind(&project_id)
            .execute(&mut *tx)
            .await?;
        }
        ProjectWorkLane::Commits => {
            sqlx::query(
                r#"
                UPDATE project_runtime_state
                SET commit_generation = commit_generation + 1,
                    commit_force_generation = CASE WHEN ? THEN commit_generation + 1
                                                   ELSE commit_force_generation END,
                    commit_limit = CASE
                        WHEN commit_unbounded = 1 OR ? THEN NULL
                        WHEN commit_limit IS NULL THEN ?
                        WHEN ? IS NULL THEN commit_limit
                        ELSE MAX(commit_limit, ?)
                    END,
                    commit_unbounded = CASE WHEN commit_unbounded = 1 OR ? THEN 1 ELSE 0 END,
                    updated_at = datetime('now')
                WHERE project_id = ?
                "#,
            )
            .bind(intent.force)
            .bind(commit_unbounded)
            .bind(commit_limit)
            .bind(commit_limit)
            .bind(commit_limit)
            .bind(commit_unbounded)
            .bind(&project_id)
            .execute(&mut *tx)
            .await?;
        }
    }

    let runtime = runtime_row_tx(&mut tx, &project_id).await?;
    let generation = runtime.generation(intent.lane);
    let effective_force = runtime.force_pending(intent.lane);
    if runtime.is_paused() {
        tx.commit().await?;
        return Ok(ProjectWorkAdmission::Deferred(ProjectDeferredWork {
            project_id,
            lane: intent.lane,
            generation,
            force: effective_force,
            paused_until: runtime.paused_until,
        }));
    }

    if let Some(existing) = active_job_tx(&mut tx, &project_id, intent.lane).await? {
        if existing.status == "running" {
            tx.commit().await?;
            return Ok(ProjectWorkAdmission::AlreadyQueued(existing));
        }
        let mut payload = merge_payload(
            &existing,
            incoming_payload,
            intent.lane,
            generation,
            effective_force,
        );
        apply_runtime_lane_payload(&mut payload, &runtime, intent.lane);
        let target_type = if intent.lane == ProjectWorkLane::Files
            && (input.job_type == JobType::ReindexRepo
                || existing.job_type == JobType::ReindexRepo.as_str())
        {
            JobType::ReindexRepo
        } else {
            input.job_type
        };
        let job = update_queued_job_tx(&mut tx, &existing, target_type, payload, input.total_items)
            .await?;
        if intent.lane == ProjectWorkLane::Commits && effective_force {
            reset_commit_cursor_tx(&mut tx, &project_id).await?;
        }
        tx.commit().await?;
        return Ok(ProjectWorkAdmission::AlreadyQueued(job));
    }

    let mut payload = incoming_payload;
    payload.insert("force".to_owned(), json!(effective_force));
    payload.insert("_work_lane".to_owned(), json!(intent.lane.as_str()));
    payload.insert("_work_generation".to_owned(), json!(generation));
    apply_runtime_lane_payload(&mut payload, &runtime, intent.lane);
    if intent.lane == ProjectWorkLane::Commits && effective_force {
        reset_commit_cursor_tx(&mut tx, &project_id).await?;
    }
    let job = insert_job_tx(&mut tx, &input, payload).await?;
    tx.commit().await?;
    Ok(ProjectWorkAdmission::Created(job))
}

/// Return the effective pause and deferred-work state for one project.
pub async fn get_project_pause(pool: &DbPool, project_id: &str) -> Result<ProjectPauseState> {
    let row = sqlx::query_as::<_, ProjectRuntimeRow>(
        r#"
        SELECT project_id, paused_at, paused_until, paused_by, pause_version,
               file_generation, file_completed_generation, file_force_generation,
               commit_generation, commit_completed_generation, commit_force_generation,
               commit_limit, commit_unbounded
        FROM project_runtime_state WHERE project_id = ?
        "#,
    )
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    match row {
        Some(row) if row.paused_at.is_some() && !row.is_paused() => {
            let (result, _) = resume_project_impl(pool, project_id, true).await?;
            Ok(result.state)
        }
        Some(row) => Ok(row.public_state()),
        None => {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?)")
                    .bind(project_id)
                    .fetch_one(pool)
                    .await?;
            if exists {
                Ok(unpaused_state(project_id))
            } else {
                Err(Error::NotFound(format!("Project not found: {project_id}")))
            }
        }
    }
}

/// Pause a project indefinitely or until the supplied UTC instant.
pub async fn set_project_pause(
    pool: &DbPool,
    project_id: &str,
    paused_by: Option<&str>,
    until: Option<DateTime<Utc>>,
) -> Result<ProjectPauseState> {
    if until.is_some_and(|until| until <= Utc::now()) {
        return Err(Error::Validation(
            "Pause expiry must be in the future".to_owned(),
        ));
    }
    let until = until.map(|value| value.to_rfc3339_opts(SecondsFormat::Nanos, true));
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
    let mut tx = pool.begin().await?;
    ensure_runtime_row(&mut tx, project_id).await?;
    let current = runtime_row_tx(&mut tx, project_id).await?;
    if current.is_paused()
        && current.paused_until == until
        && current.paused_by.as_deref() == paused_by
    {
        tx.commit().await?;
        return Ok(current.public_state());
    }
    sqlx::query(
        r#"
        UPDATE project_runtime_state
        SET paused_at = ?, paused_until = ?, paused_by = ?,
            pause_version = pause_version + 1, updated_at = datetime('now')
        WHERE project_id = ?
        "#,
    )
    .bind(now)
    .bind(until)
    .bind(paused_by)
    .bind(project_id)
    .execute(&mut *tx)
    .await?;
    let row = runtime_row_tx(&mut tx, project_id).await?;
    tx.commit().await?;
    Ok(row.public_state())
}

fn canonical_payload(runtime: &ProjectRuntimeRow, lane: ProjectWorkLane) -> Map<String, Value> {
    let generation = runtime.generation(lane);
    let mut payload = Map::new();
    payload.insert("force".to_owned(), json!(runtime.force_pending(lane)));
    payload.insert("_work_lane".to_owned(), json!(lane.as_str()));
    payload.insert("_work_generation".to_owned(), json!(generation));
    if lane == ProjectWorkLane::Commits
        && runtime.commit_unbounded == 0
        && runtime.commit_limit.is_some()
    {
        payload.insert("limit".to_owned(), json!(runtime.commit_limit));
    }
    payload
}

fn apply_runtime_lane_payload(
    payload: &mut Map<String, Value>,
    runtime: &ProjectRuntimeRow,
    lane: ProjectWorkLane,
) {
    if lane != ProjectWorkLane::Commits {
        return;
    }
    if runtime.commit_unbounded != 0 {
        payload.remove("limit");
    } else if let Some(limit) = runtime.commit_limit {
        payload.insert("limit".to_owned(), json!(limit));
    } else {
        payload.remove("limit");
    }
}

async fn materialise_lane_tx(
    tx: &mut Transaction<'_, Sqlite>,
    runtime: &ProjectRuntimeRow,
    lane: ProjectWorkLane,
) -> Result<Option<Job>> {
    let pending = match lane {
        ProjectWorkLane::Files => runtime.file_generation > runtime.file_completed_generation,
        ProjectWorkLane::Commits => runtime.commit_generation > runtime.commit_completed_generation,
    };
    if !pending {
        return Ok(None);
    }
    let job_type = match lane {
        ProjectWorkLane::Files => JobType::ReindexRepo,
        ProjectWorkLane::Commits => JobType::SyncCommits,
    };
    let payload = canonical_payload(runtime, lane);
    if let Some(existing) = active_job_tx(tx, &runtime.project_id, lane).await? {
        if existing.status != "running" {
            let mut merged = merge_payload(
                &existing,
                payload,
                lane,
                runtime.generation(lane),
                runtime.force_pending(lane),
            );
            apply_runtime_lane_payload(&mut merged, runtime, lane);
            update_queued_job_tx(tx, &existing, job_type, merged, None).await?;
            if lane == ProjectWorkLane::Commits && runtime.force_pending(lane) {
                reset_commit_cursor_tx(tx, &runtime.project_id).await?;
            }
        }
        return Ok(None);
    }
    let input = CreateJob::new(crate::models::new_id(), job_type).with_project(&runtime.project_id);
    if lane == ProjectWorkLane::Commits && runtime.force_pending(lane) {
        reset_commit_cursor_tx(tx, &runtime.project_id).await?;
    }
    insert_job_tx(tx, &input, payload).await.map(Some)
}

async fn resume_project_impl(
    pool: &DbPool,
    project_id: &str,
    due_only: bool,
) -> Result<(ProjectResumeResult, bool)> {
    let mut tx = pool.begin().await?;
    ensure_runtime_row(&mut tx, project_id).await?;
    let cleared = if due_only {
        sqlx::query(
            r#"
            UPDATE project_runtime_state
            SET paused_at = NULL, paused_until = NULL, paused_by = NULL,
                pause_version = pause_version + 1, updated_at = datetime('now')
            WHERE project_id = ? AND paused_at IS NOT NULL AND paused_until IS NOT NULL
              AND julianday(paused_until) <= julianday('now')
            "#,
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0
    } else {
        sqlx::query(
            r#"
            UPDATE project_runtime_state
            SET paused_at = NULL, paused_until = NULL, paused_by = NULL,
                pause_version = CASE WHEN paused_at IS NULL THEN pause_version
                                     ELSE pause_version + 1 END,
                updated_at = datetime('now')
            WHERE project_id = ?
            "#,
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        true
    };

    if !cleared {
        let state = runtime_row_tx(&mut tx, project_id).await?.public_state();
        tx.commit().await?;
        return Ok((
            ProjectResumeResult {
                state,
                resumed_jobs: 0,
                queued_jobs: Vec::new(),
            },
            false,
        ));
    }

    let resumed_jobs = sqlx::query(
        r#"
        UPDATE jobs
        SET status = 'pending', blocked_reason = NULL, last_error = NULL,
            locked_at = NULL, locked_by = NULL, scheduled_at = NULL
        WHERE project_id = ? AND status = 'paused' AND blocked_reason = ?
        "#,
    )
    .bind(project_id)
    .bind(PROJECT_PAUSED_REASON)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    let runtime = runtime_row_tx(&mut tx, project_id).await?;
    let mut queued_jobs = Vec::new();
    if let Some(job) = materialise_lane_tx(&mut tx, &runtime, ProjectWorkLane::Files).await? {
        queued_jobs.push(job);
    }
    if let Some(job) = materialise_lane_tx(&mut tx, &runtime, ProjectWorkLane::Commits).await? {
        queued_jobs.push(job);
    }
    let state = runtime_row_tx(&mut tx, project_id).await?.public_state();
    tx.commit().await?;
    Ok((
        ProjectResumeResult {
            state,
            resumed_jobs,
            queued_jobs,
        },
        true,
    ))
}

/// Resume a project and materialise any coalesced work. Repeated calls are safe.
pub async fn resume_project(pool: &DbPool, project_id: &str) -> Result<ProjectResumeResult> {
    resume_project_impl(pool, project_id, false)
        .await
        .map(|(result, _)| result)
}

/// The LLM providers named by projects whose timed pause has expired. Projects
/// on the server's default providers aren't listed.
pub async fn list_due_project_llm_providers(pool: &DbPool) -> Result<Vec<String>> {
    sqlx::query_scalar(
        r#"
        SELECT DISTINCT projects.llm_provider_id
        FROM project_runtime_state AS runtime
        JOIN projects ON projects.id = runtime.project_id
        WHERE runtime.paused_at IS NOT NULL AND runtime.paused_until IS NOT NULL
          AND julianday(runtime.paused_until) <= julianday('now')
          AND projects.llm_provider_id IS NOT NULL
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(Error::Database)
}

/// Resume expired timed pauses of the projects on one LLM provider (`None` for
/// the server's default). This is idempotent across concurrent workers.
pub async fn resume_due_projects(
    pool: &DbPool,
    llm_provider_id: Option<&str>,
    limit: i64,
) -> Result<Vec<ProjectResumeResult>> {
    let project_ids: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT project_id FROM project_runtime_state
        WHERE paused_at IS NOT NULL AND paused_until IS NOT NULL
          AND julianday(paused_until) <= julianday('now')
          AND (SELECT llm_provider_id FROM projects
               WHERE projects.id = project_runtime_state.project_id) IS ?
        ORDER BY paused_until ASC
        LIMIT ?
        "#,
    )
    .bind(llm_provider_id)
    .bind(limit.max(1))
    .fetch_all(pool)
    .await?;
    let mut results = Vec::with_capacity(project_ids.len());
    for project_id in project_ids {
        let (result, resumed) = resume_project_impl(pool, &project_id, true).await?;
        if resumed {
            results.push(result);
        }
    }
    Ok(results)
}

/// Read terminal cancellation before pause so cancellation always wins races.
pub async fn job_run_control(pool: &DbPool, job_id: &str) -> Result<JobRunControl> {
    let row: Option<(String, i64)> = sqlx::query_as(
        r#"
        SELECT job.status,
               EXISTS(
                   SELECT 1 FROM project_runtime_state AS runtime
                   WHERE runtime.project_id = job.project_id
                     AND runtime.paused_at IS NOT NULL
                     AND (runtime.paused_until IS NULL
                          OR julianday(runtime.paused_until) > julianday('now'))
               ) AS project_paused
        FROM jobs AS job
        WHERE job.id = ?
        "#,
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;

    Ok(match row {
        Some((status, _)) if status == "cancelled" => JobRunControl::Cancelled,
        Some((status, paused)) if status == "running" && paused != 0 => {
            JobRunControl::ProjectPaused
        }
        Some((status, _)) if status == "running" => JobRunControl::Continue,
        Some((status, _)) if status == "paused" => JobRunControl::ProjectPaused,
        _ => JobRunControl::Cancelled,
    })
}

async fn advance_project_work_tx(tx: &mut Transaction<'_, Sqlite>, job: &Job) -> Result<Vec<Job>> {
    let Some(project_id) = job.project_id.as_deref() else {
        return Ok(Vec::new());
    };
    let payload = payload_from_job(&job);
    let Some(generation) = payload.get("_work_generation").and_then(Value::as_i64) else {
        return Ok(Vec::new());
    };
    let lane = match payload.get("_work_lane").and_then(Value::as_str) {
        Some("files") => ProjectWorkLane::Files,
        Some("commits") => ProjectWorkLane::Commits,
        _ => return Ok(Vec::new()),
    };
    ensure_runtime_row(tx, project_id).await?;
    match lane {
        ProjectWorkLane::Files => {
            sqlx::query(
                r#"
                UPDATE project_runtime_state
                SET file_completed_generation = MAX(file_completed_generation, ?),
                    updated_at = datetime('now')
                WHERE project_id = ?
                "#,
            )
            .bind(generation)
            .bind(project_id)
            .execute(&mut **tx)
            .await?;
        }
        ProjectWorkLane::Commits => {
            sqlx::query(
                r#"
                UPDATE project_runtime_state
                SET commit_completed_generation = MAX(commit_completed_generation, ?),
                    commit_limit = CASE WHEN commit_generation <= ? THEN NULL ELSE commit_limit END,
                    commit_unbounded = CASE WHEN commit_generation <= ? THEN 0 ELSE commit_unbounded END,
                    updated_at = datetime('now')
                WHERE project_id = ?
                "#,
            )
            .bind(generation)
            .bind(generation)
            .bind(generation)
            .bind(project_id)
            .execute(&mut **tx)
            .await?;
        }
    }
    let runtime = runtime_row_tx(tx, project_id).await?;
    let mut queued = Vec::new();
    if !runtime.is_paused() {
        if let Some(job) = materialise_lane_tx(tx, &runtime, lane).await? {
            queued.push(job);
        }
    }
    Ok(queued)
}

/// A `None` result keeps whatever the processor already stored via
/// `set_job_result` (issue #42: heal counts were being erased on completion).
/// Complete an owned project job and advance its work generation atomically.
pub async fn complete_project_job_owned(
    pool: &DbPool,
    job_id: &str,
    worker_id: &str,
    result: Option<&JobResult>,
) -> Result<Option<(Job, Vec<Job>)>> {
    let result = result.map(|value| serde_json::to_string(value).unwrap_or_default());
    let mut tx = pool.begin().await?;
    let job = sqlx::query_as::<_, Job>(
        r#"
        UPDATE jobs SET
            status = 'completed', completed_at = datetime('now'),
            locked_at = NULL, locked_by = NULL, result = COALESCE(?, result), blocked_reason = NULL
        WHERE id = ? AND status = 'running' AND locked_by = ?
          AND NOT EXISTS (
              SELECT 1 FROM project_runtime_state AS runtime
              WHERE runtime.project_id = jobs.project_id
                AND runtime.paused_at IS NOT NULL
                AND (runtime.paused_until IS NULL
                     OR julianday(runtime.paused_until) > julianday('now'))
          )
        RETURNING *
        "#,
    )
    .bind(result)
    .bind(job_id)
    .bind(worker_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(job) = job else {
        tx.commit().await?;
        return Ok(None);
    };
    let queued = advance_project_work_tx(&mut tx, &job).await?;
    tx.commit().await?;
    Ok(Some((job, queued)))
}

/// Record that a completed work generation may now schedule its coalesced successor.
pub async fn complete_project_work_for_job(pool: &DbPool, job_id: &str) -> Result<Vec<Job>> {
    let job = super::jobs::get_job(pool, job_id).await?;
    let mut tx = pool.begin().await?;
    let queued = advance_project_work_tx(&mut tx, &job).await?;
    tx.commit().await?;
    Ok(queued)
}

/// Check whether one provider-backed item has already completed for this job.
pub async fn is_job_item_checkpointed(
    pool: &DbPool,
    job_id: &str,
    item_kind: &str,
    item_key: &str,
    input_hash: &str,
) -> Result<bool> {
    sqlx::query_scalar(
        r#"
        SELECT EXISTS(
            SELECT 1 FROM job_item_checkpoints
            WHERE job_id = ? AND item_kind = ? AND item_key = ? AND input_hash = ?
        )
        "#,
    )
    .bind(job_id)
    .bind(item_kind)
    .bind(item_key)
    .bind(input_hash)
    .fetch_one(pool)
    .await
    .map_err(Error::Database)
}

/// Mark one provider-backed item complete. Repeated writes are idempotent.
pub async fn record_job_item_checkpoint(
    pool: &DbPool,
    job_id: &str,
    item_kind: &str,
    item_key: &str,
    input_hash: &str,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT OR IGNORE INTO job_item_checkpoints
            (job_id, item_kind, item_key, input_hash)
        VALUES (?, ?, ?, ?)
        "#,
    )
    .bind(job_id)
    .bind(item_kind)
    .bind(item_key)
    .bind(input_hash)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::db::{
        cancel_job, claim_job, create_project, get_job, init_pool, migrate, pause_job_for_project,
        pause_job_owned, resume_paused_jobs, CreateProject,
    };

    async fn setup() -> DbPool {
        let pool = init_pool(":memory:").await.unwrap();
        migrate(&pool).await.unwrap();
        create_project(
            &pool,
            CreateProject {
                id: "project-1".to_owned(),
                slug: "project-1".to_owned(),
                name: "Project 1".to_owned(),
                provider: "local".to_owned(),
                root_path: "/tmp/project-1".to_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        pool
    }

    fn file_job(id: &str, job_type: JobType, force: bool) -> CreateJob {
        CreateJob::new(id.to_owned(), job_type)
            .with_project("project-1")
            .with_payload(json!({ "files": ["src/lib.rs"], "force": force }))
    }

    #[tokio::test]
    async fn paused_admission_is_deferred_and_resume_materialises_once() {
        let pool = setup().await;
        set_project_pause(&pool, "project-1", Some("user-1"), None)
            .await
            .unwrap();

        let admission = admit_project_work(
            &pool,
            file_job("request-job", JobType::IndexRepo, false),
            DeferredWorkIntent::file_changes(),
        )
        .await
        .unwrap();
        assert!(admission.is_deferred());
        assert!(claim_job(&pool, "worker-1").await.unwrap().is_none());
        let queued_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queued_count, 0);

        let resumed = resume_project(&pool, "project-1").await.unwrap();
        assert_eq!(resumed.queued_jobs.len(), 1);
        assert_eq!(resumed.queued_jobs[0].job_type, "reindex_repo");
        let second = resume_project(&pool, "project-1").await.unwrap();
        assert!(second.queued_jobs.is_empty());
        let queued_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(queued_count, 1);
    }

    #[tokio::test]
    async fn file_lane_upgrades_in_place_and_schedules_one_successor() {
        let pool = setup().await;
        let first = admit_project_work(
            &pool,
            file_job("file-job", JobType::IndexRepo, false),
            DeferredWorkIntent::file_changes(),
        )
        .await
        .unwrap();
        assert!(first.is_created());

        let upgraded = admit_project_work(
            &pool,
            file_job("reindex-job", JobType::ReindexRepo, true),
            DeferredWorkIntent::reindex(true),
        )
        .await
        .unwrap();
        let upgraded = upgraded.job().unwrap();
        assert_eq!(upgraded.id, "file-job");
        assert_eq!(upgraded.job_type, "reindex_repo");
        assert!(payload_from_job(upgraded)["force"].as_bool().unwrap());

        let running = claim_job(&pool, "worker-1").await.unwrap().unwrap();
        let collision = admit_project_work(
            &pool,
            file_job("later-job", JobType::IndexRepo, false),
            DeferredWorkIntent::file_changes(),
        )
        .await
        .unwrap();
        assert_eq!(collision.job().unwrap().id, running.id);

        let (_, successors) = complete_project_job_owned(&pool, &running.id, "worker-1", None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(successors.len(), 1);
        assert_eq!(successors[0].job_type, "reindex_repo");
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE project_id = ? AND status IN ('pending','running','retry','paused')",
        )
        .bind("project-1")
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(active, 1);
    }

    #[tokio::test]
    async fn timed_pause_expires_and_materialises_without_losing_intent() {
        let pool = setup().await;
        set_project_pause(
            &pool,
            "project-1",
            None,
            Some(Utc::now() + chrono::Duration::milliseconds(40)),
        )
        .await
        .unwrap();
        admit_project_work(
            &pool,
            file_job("deferred", JobType::ReindexRepo, true),
            DeferredWorkIntent::reindex(true),
        )
        .await
        .unwrap();

        tokio::time::sleep(Duration::from_millis(70)).await;
        let state = get_project_pause(&pool, "project-1").await.unwrap();
        assert!(!state.paused);
        let job = claim_job(&pool, "worker-1").await.unwrap().unwrap();
        assert_eq!(job.job_type, "reindex_repo");
        assert!(payload_from_job(&job)["force"].as_bool().unwrap());
    }

    #[tokio::test]
    async fn timed_resume_sweep_materialises_without_health_polling() {
        let pool = setup().await;
        set_project_pause(
            &pool,
            "project-1",
            None,
            Some(Utc::now() + chrono::Duration::milliseconds(30)),
        )
        .await
        .unwrap();
        admit_project_work(
            &pool,
            file_job("deferred", JobType::IndexRepo, false),
            DeferredWorkIntent::file_changes(),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        let resumed = resume_due_projects(&pool, None, 10).await.unwrap();
        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].queued_jobs.len(), 1);
        assert!(claim_job(&pool, "worker-1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn provider_recovery_does_not_resume_project_paused_job() {
        let pool = setup().await;
        admit_project_work(
            &pool,
            file_job("file-job", JobType::IndexRepo, false),
            DeferredWorkIntent::file_changes(),
        )
        .await
        .unwrap();
        let running = claim_job(&pool, "worker-1").await.unwrap().unwrap();
        set_project_pause(&pool, "project-1", None, None)
            .await
            .unwrap();
        let paused = pause_job_for_project(&pool, &running.id, "worker-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            paused.blocked_reason.as_deref(),
            Some(PROJECT_PAUSED_REASON)
        );
        assert_eq!(resume_paused_jobs(&pool, None).await.unwrap(), 0);
        assert_eq!(
            super::super::jobs::get_job(&pool, &running.id)
                .await
                .unwrap()
                .status,
            "paused"
        );
    }

    /// A job paused by a provider rate limit, whose project is paused
    /// afterwards, is not resumed by provider recovery: it moves to the
    /// project pause and comes back only with the project's resume.
    #[tokio::test]
    async fn provider_recovery_hands_a_provider_paused_job_to_the_project_pause() {
        let pool = setup().await;
        admit_project_work(
            &pool,
            file_job("file-job", JobType::IndexRepo, false),
            DeferredWorkIntent::file_changes(),
        )
        .await
        .unwrap();
        let running = claim_job(&pool, "worker-1").await.unwrap().unwrap();
        pause_job_owned(&pool, &running.id, "worker-1", "429 from the provider")
            .await
            .unwrap()
            .unwrap();
        set_project_pause(&pool, "project-1", None, None)
            .await
            .unwrap();

        assert_eq!(resume_paused_jobs(&pool, None).await.unwrap(), 0);
        let held = get_job(&pool, &running.id).await.unwrap();
        assert_eq!(held.status, "paused");
        assert_eq!(held.blocked_reason.as_deref(), Some(PROJECT_PAUSED_REASON));
        // A second recovery leaves it where it is.
        assert_eq!(resume_paused_jobs(&pool, None).await.unwrap(), 0);
        assert!(claim_job(&pool, "worker-1").await.unwrap().is_none());

        let resumed = resume_project(&pool, "project-1").await.unwrap();
        assert_eq!(resumed.resumed_jobs, 1);
        assert_eq!(get_job(&pool, &running.id).await.unwrap().status, "pending");
    }

    /// Provider recovery still resumes a provider-paused job of a project
    /// that is not paused.
    #[tokio::test]
    async fn provider_recovery_resumes_a_provider_paused_job_of_a_running_project() {
        let pool = setup().await;
        admit_project_work(
            &pool,
            file_job("file-job", JobType::IndexRepo, false),
            DeferredWorkIntent::file_changes(),
        )
        .await
        .unwrap();
        let running = claim_job(&pool, "worker-1").await.unwrap().unwrap();
        pause_job_owned(&pool, &running.id, "worker-1", "429 from the provider")
            .await
            .unwrap()
            .unwrap();

        assert_eq!(resume_paused_jobs(&pool, None).await.unwrap(), 1);
        let job = get_job(&pool, &running.id).await.unwrap();
        assert_eq!(job.status, "pending");
        assert_eq!(job.blocked_reason, None);
    }

    #[tokio::test]
    async fn normal_pause_read_does_not_create_runtime_row() {
        let pool = setup().await;
        sqlx::query("DELETE FROM project_runtime_state WHERE project_id = ?")
            .bind("project-1")
            .execute(&pool)
            .await
            .unwrap();
        assert!(!get_project_pause(&pool, "project-1").await.unwrap().paused);
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM project_runtime_state WHERE project_id = ?")
                .bind("project-1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn cancellation_wins_over_late_pause_and_completion() {
        let pool = setup().await;
        admit_project_work(
            &pool,
            file_job("file-job", JobType::IndexRepo, false),
            DeferredWorkIntent::file_changes(),
        )
        .await
        .unwrap();
        let running = claim_job(&pool, "worker-1").await.unwrap().unwrap();
        cancel_job(&pool, &running.id).await.unwrap();
        set_project_pause(&pool, "project-1", None, None)
            .await
            .unwrap();

        assert!(pause_job_for_project(&pool, &running.id, "worker-1")
            .await
            .unwrap()
            .is_none());
        assert!(
            complete_project_job_owned(&pool, &running.id, "worker-1", None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            get_job(&pool, &running.id).await.unwrap().status,
            "cancelled"
        );
    }

    #[tokio::test]
    async fn checkpoint_round_trip_is_idempotent() {
        let pool = setup().await;
        let job =
            super::super::jobs::create_job(&pool, file_job("file-job", JobType::ReindexRepo, true))
                .await
                .unwrap();
        assert!(
            !is_job_item_checkpointed(&pool, &job.id, "file", "src/lib.rs", "hash-1")
                .await
                .unwrap()
        );
        record_job_item_checkpoint(&pool, &job.id, "file", "src/lib.rs", "hash-1")
            .await
            .unwrap();
        record_job_item_checkpoint(&pool, &job.id, "file", "src/lib.rs", "hash-1")
            .await
            .unwrap();
        assert!(
            is_job_item_checkpointed(&pool, &job.id, "file", "src/lib.rs", "hash-1")
                .await
                .unwrap()
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_item_checkpoints")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn deferred_force_commit_sync_resets_cursor_only_on_resume() {
        let pool = setup().await;
        sqlx::query("UPDATE projects SET sync_cursor = 'abc123' WHERE id = 'project-1'")
            .execute(&pool)
            .await
            .unwrap();
        set_project_pause(&pool, "project-1", None, None)
            .await
            .unwrap();
        let input = CreateJob::new("commit-job".to_owned(), JobType::SyncCommits)
            .with_project("project-1")
            .with_payload(json!({ "force": true, "limit": 25 }));
        assert!(
            admit_project_work(&pool, input, DeferredWorkIntent::sync_commits(true))
                .await
                .unwrap()
                .is_deferred()
        );
        let cursor: Option<String> =
            sqlx::query_scalar("SELECT sync_cursor FROM projects WHERE id = 'project-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(cursor.as_deref(), Some("abc123"));

        let resumed = resume_project(&pool, "project-1").await.unwrap();
        assert_eq!(resumed.queued_jobs.len(), 1);
        let cursor: Option<String> =
            sqlx::query_scalar("SELECT sync_cursor FROM projects WHERE id = 'project-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(cursor.is_none());
        let payload = payload_from_job(&resumed.queued_jobs[0]);
        assert_eq!(payload["limit"].as_i64(), Some(25));
        assert_eq!(payload["force"].as_bool(), Some(true));
    }

    #[tokio::test]
    async fn queued_commit_limits_use_max_then_unbounded_wins() {
        let pool = setup().await;
        let bounded = |id: &str, limit: Option<i64>| {
            let mut payload = json!({ "force": false });
            if let Some(limit) = limit {
                payload["limit"] = json!(limit);
            }
            CreateJob::new(id.to_owned(), JobType::SyncCommits)
                .with_project("project-1")
                .with_payload(payload)
        };

        admit_project_work(
            &pool,
            bounded("commit-100", Some(100)),
            DeferredWorkIntent::sync_commits(false),
        )
        .await
        .unwrap();
        let merged = admit_project_work(
            &pool,
            bounded("commit-10", Some(10)),
            DeferredWorkIntent::sync_commits(false),
        )
        .await
        .unwrap();
        assert_eq!(
            payload_from_job(merged.job().unwrap())["limit"].as_i64(),
            Some(100)
        );

        let unbounded = admit_project_work(
            &pool,
            bounded("commit-all", None),
            DeferredWorkIntent::sync_commits(false),
        )
        .await
        .unwrap();
        assert!(payload_from_job(unbounded.job().unwrap())
            .get("limit")
            .is_none());
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE project_id = 'project-1' AND status = 'pending'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(active, 1);
    }

    #[tokio::test]
    async fn resumed_unbounded_commit_intent_removes_existing_limit() {
        let pool = setup().await;
        let limited = CreateJob::new("commit-10".to_owned(), JobType::SyncCommits)
            .with_project("project-1")
            .with_payload(json!({ "force": false, "limit": 10 }));
        admit_project_work(&pool, limited, DeferredWorkIntent::sync_commits(false))
            .await
            .unwrap();
        set_project_pause(&pool, "project-1", None, None)
            .await
            .unwrap();
        let unbounded = CreateJob::new("commit-all".to_owned(), JobType::SyncCommits)
            .with_project("project-1")
            .with_payload(json!({ "force": false }));
        assert!(
            admit_project_work(&pool, unbounded, DeferredWorkIntent::sync_commits(false),)
                .await
                .unwrap()
                .is_deferred()
        );

        resume_project(&pool, "project-1").await.unwrap();
        let job = get_job(&pool, "commit-10").await.unwrap();
        assert!(payload_from_job(&job).get("limit").is_none());
    }

    #[tokio::test]
    async fn each_llm_provider_resumes_only_its_own_projects() {
        let pool = setup().await;
        sqlx::query(
            "INSERT INTO projects (id, slug, name, provider, root_path) VALUES ('project-own', 'project-own', 'Own', 'local', '/tmp/own')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO llm_providers (id, name) VALUES ('own-id', 'own')")
            .execute(&pool)
            .await
            .unwrap();
        super::super::set_project_llm_provider_id(&pool, "project-own", Some("own-id"))
            .await
            .unwrap();
        for (job, project) in [("job-default", "project-1"), ("job-own", "project-own")] {
            sqlx::query(
                "INSERT INTO jobs (id, type, status, project_id, blocked_reason) VALUES (?, 'index_repo', 'paused', ?, 'provider_unavailable')",
            )
            .bind(job)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
        }
        let status = |id: &'static str| {
            let pool = pool.clone();
            async move { get_job(&pool, id).await.unwrap().status }
        };

        assert_eq!(
            super::super::list_paused_job_llm_providers(&pool)
                .await
                .unwrap(),
            vec!["own-id".to_string()]
        );
        assert_eq!(resume_paused_jobs(&pool, None).await.unwrap(), 1);
        assert_eq!(status("job-default").await, "pending");
        assert_eq!(status("job-own").await, "paused");
        assert_eq!(
            super::super::resume_one_paused_job(&pool, None)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            super::super::resume_one_paused_job(&pool, Some("own-id"))
                .await
                .unwrap(),
            1
        );
        assert_eq!(status("job-own").await, "pending");

        // Expired timed pauses follow the same rule.
        for project in ["project-1", "project-own"] {
            set_project_pause(&pool, project, None, None).await.unwrap();
        }
        sqlx::query("UPDATE project_runtime_state SET paused_until = datetime('now', '-1 minute')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            list_due_project_llm_providers(&pool).await.unwrap(),
            vec!["own-id".to_string()]
        );
        assert_eq!(resume_due_projects(&pool, None, 10).await.unwrap().len(), 1);
        assert_eq!(
            list_due_project_llm_providers(&pool).await.unwrap(),
            vec!["own-id".to_string()],
            "the default's sweep leaves the other provider's project paused"
        );
        assert_eq!(
            resume_due_projects(&pool, Some("own-id"), 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
