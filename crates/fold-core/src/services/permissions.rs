//! Permission service for centralized access control.
//!
//! Handles checking if users have access to projects based on:
//! - Direct user -> project membership
//! - Group membership (user -> group -> project)
//! - Global admin role (bypass all project checks)

use tracing::debug;

use crate::db::DbPool;
use crate::error::Result;

/// Project-level access role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectAccess {
    /// No access to the project.
    NoAccess,
    /// Read-only access to the project.
    Viewer,
    /// Read and write access to the project.
    Member,
}

impl ProjectAccess {
    /// Check if this access level is greater than or equal to another.
    pub fn is_at_least(&self, other: ProjectAccess) -> bool {
        match (self, other) {
            (ProjectAccess::Member, ProjectAccess::Member) => true,
            (ProjectAccess::Member, ProjectAccess::Viewer) => true,
            (ProjectAccess::Member, ProjectAccess::NoAccess) => true,
            (ProjectAccess::Viewer, ProjectAccess::Viewer) => true,
            (ProjectAccess::Viewer, ProjectAccess::NoAccess) => true,
            (ProjectAccess::NoAccess, ProjectAccess::NoAccess) => true,
            _ => false,
        }
    }
}

/// Service for checking permissions.
#[derive(Clone)]
pub struct PermissionService {
    db: DbPool,
}

impl PermissionService {
    /// Create a new permission service.
    pub fn new(db: DbPool) -> Self {
        Self { db }
    }

    /// Check project access for a user via direct membership or group membership.
    ///
    /// Returns the highest privilege level available (member > viewer > no access).
    /// This query checks both:
    /// - Direct membership in `project_members` table
    /// - Group-based membership via `project_group_members` and `group_members`
    pub async fn check_project_access(
        &self,
        user_id: &str,
        project_id: &str,
    ) -> Result<ProjectAccess> {
        // The outer aggregate (MAX/COUNT) always returns a single row, and the
        // CASE...ELSE NULL produces a NULL `highest_role` when there is no
        // membership. The column type MUST therefore be Option<String>: with a
        // bare String, sqlx-sqlite silently coerced NULL into an empty string,
        // which fell into the `Some((_,))` arm below and granted Viewer access
        // to every user on every project -- a critical cross-tenant read leak.
        let access: Option<(Option<String>,)> = sqlx::query_as(
            r#"
            SELECT
                CASE
                    WHEN MAX(CASE WHEN role = 'member' THEN 1 ELSE 0 END) = 1 THEN 'member'
                    WHEN COUNT(*) > 0 THEN 'viewer'
                    ELSE NULL
                END as highest_role
            FROM (
                -- Direct user membership
                SELECT role FROM project_members
                WHERE user_id = ? AND project_id = ?

                UNION ALL

                -- Group-based membership
                SELECT pgm.role
                FROM project_group_members pgm
                INNER JOIN group_members gm ON pgm.group_id = gm.group_id
                WHERE gm.user_id = ? AND pgm.project_id = ?
            ) as access_sources
            "#,
        )
        .bind(user_id)
        .bind(project_id)
        .bind(user_id)
        .bind(project_id)
        .fetch_optional(&self.db)
        .await?;

        let access = match access {
            Some((Some(role),)) if role == "member" => ProjectAccess::Member,
            Some((Some(_),)) => ProjectAccess::Viewer,
            _ => ProjectAccess::NoAccess,
        };

        debug!(
            user_id = %user_id,
            project_id = %project_id,
            access = ?access,
            "Checked project access"
        );

        Ok(access)
    }

    /// Check if user can read from a project.
    ///
    /// Admins have global read access. Other users need at least viewer role.
    pub async fn can_read_project(
        &self,
        user_id: &str,
        project_id: &str,
        user_role: &str,
    ) -> Result<bool> {
        // Admins have global access
        if user_role == "admin" {
            debug!(user_id = %user_id, project_id = %project_id, "Admin bypass: read access");
            return Ok(true);
        }

        let access = self.check_project_access(user_id, project_id).await?;
        let can_read = !matches!(access, ProjectAccess::NoAccess);

        debug!(
            user_id = %user_id,
            project_id = %project_id,
            can_read = can_read,
            "Checked read access"
        );

        Ok(can_read)
    }

    /// Check if user can write to a project.
    ///
    /// Admins have global write access. Other users need member role.
    pub async fn can_write_project(
        &self,
        user_id: &str,
        project_id: &str,
        user_role: &str,
    ) -> Result<bool> {
        // Admins have global access
        if user_role == "admin" {
            debug!(user_id = %user_id, project_id = %project_id, "Admin bypass: write access");
            return Ok(true);
        }

        let access = self.check_project_access(user_id, project_id).await?;
        let can_write = matches!(access, ProjectAccess::Member);

        debug!(
            user_id = %user_id,
            project_id = %project_id,
            can_write = can_write,
            "Checked write access"
        );

        Ok(can_write)
    }

    /// Check project access considering both token scoping and membership.
    ///
    /// If the token has project_ids scoping, the project_id must be in the list.
    /// Then checks membership-based access as normal.
    pub async fn check_project_access_with_token(
        &self,
        user_id: &str,
        project_id: &str,
        token_project_ids: Option<&[String]>,
    ) -> Result<ProjectAccess> {
        // `None` is unrestricted. A present empty list is deliberately
        // deny-all so malformed stored scope data cannot broaden access.
        if token_project_ids.is_some_and(|ids| !ids.iter().any(|id| id == project_id)) {
            debug!(
                user_id = %user_id,
                project_id = %project_id,
                token_project_count = token_project_ids.map_or(0, <[String]>::len),
                "Token project_ids restriction blocks access"
            );
            return Ok(ProjectAccess::NoAccess);
        }

        // Then check membership-based access
        self.check_project_access(user_id, project_id).await
    }

    /// Get all projects accessible to a user.
    ///
    /// Returns projects where the user has direct membership, group membership,
    /// or is an admin.
    pub async fn get_accessible_projects(
        &self,
        user_id: &str,
        user_role: &str,
    ) -> Result<Vec<String>> {
        // Admins have access to all projects
        if user_role == "admin" {
            let projects: Vec<(String,)> = sqlx::query_as("SELECT id FROM projects")
                .fetch_all(&self.db)
                .await?;
            return Ok(projects.into_iter().map(|(id,)| id).collect());
        }

        // Non-admins: direct + group-based membership
        let projects: Vec<(String,)> = sqlx::query_as(
            r#"
            SELECT DISTINCT project_id FROM (
                -- Direct membership
                SELECT project_id FROM project_members
                WHERE user_id = ?

                UNION

                -- Group-based membership
                SELECT pgm.project_id
                FROM project_group_members pgm
                INNER JOIN group_members gm ON pgm.group_id = gm.group_id
                WHERE gm.user_id = ?
            )
            "#,
        )
        .bind(user_id)
        .bind(user_id)
        .fetch_all(&self.db)
        .await?;

        Ok(projects.into_iter().map(|(id,)| id).collect())
    }

    /// Check if user can manage project members (admin-level operation).
    ///
    /// Only global admins can manage project members.
    pub async fn can_manage_project_members(&self, user_role: &str) -> bool {
        user_role == "admin"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        add_group_member, add_project_group_member, add_project_member, create_group,
        create_project, create_user, init_pool, migrate, CreateProject, CreateUser, UserRole,
    };

    const PROJECT_A: &str = "11111111-aaaa-4bbb-8ccc-000000000001";
    const PROJECT_B: &str = "11111111-aaaa-4bbb-8ccc-000000000002";
    const SLUG_A: &str = "project-a";
    const USER: &str = "user-1";
    const GROUP: &str = "group-1";

    async fn setup() -> (DbPool, PermissionService) {
        let pool = init_pool(":memory:").await.unwrap();
        migrate(&pool).await.unwrap();

        for (id, slug) in [(PROJECT_A, SLUG_A), (PROJECT_B, "project-b")] {
            create_project(
                &pool,
                CreateProject {
                    id: id.to_string(),
                    slug: slug.to_string(),
                    name: slug.to_string(),
                    description: None,
                    provider: "local".to_string(),
                    root_path: "/tmp/perm-test".to_string(),
                    remote_owner: None,
                    remote_repo: None,
                    remote_branch: None,
                    access_token: None,
                    connected_account_id: None,
                    project_group: None,
                    index_patterns: None,
                    ignore_patterns: None,
                },
            )
            .await
            .unwrap();
        }

        create_user(
            &pool,
            CreateUser {
                id: USER.to_string(),
                provider: "test".to_string(),
                subject: USER.to_string(),
                email: None,
                display_name: None,
                avatar_url: None,
                role: UserRole::Member,
            },
        )
        .await
        .unwrap();

        let service = PermissionService::new(pool.clone());
        (pool, service)
    }

    async fn put_user_in_group_on_project(pool: &DbPool, project_id: &str, role: &str) {
        create_group(pool, GROUP, "Test Group", None, None)
            .await
            .unwrap();
        add_group_member(pool, GROUP, USER, None).await.unwrap();
        add_project_group_member(pool, project_id, GROUP, role, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn no_membership_means_no_access() {
        let (_pool, svc) = setup().await;
        let access = svc.check_project_access(USER, PROJECT_A).await.unwrap();
        assert_eq!(access, ProjectAccess::NoAccess);
        assert!(!svc
            .can_read_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
        assert!(!svc
            .can_write_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn direct_member_can_read_and_write() {
        let (pool, svc) = setup().await;
        add_project_member(&pool, PROJECT_A, USER, "member", None)
            .await
            .unwrap();
        assert_eq!(
            svc.check_project_access(USER, PROJECT_A).await.unwrap(),
            ProjectAccess::Member
        );
        assert!(svc
            .can_read_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
        assert!(svc
            .can_write_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn direct_viewer_reads_but_cannot_write() {
        let (pool, svc) = setup().await;
        add_project_member(&pool, PROJECT_A, USER, "viewer", None)
            .await
            .unwrap();
        assert_eq!(
            svc.check_project_access(USER, PROJECT_A).await.unwrap(),
            ProjectAccess::Viewer
        );
        assert!(svc
            .can_read_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
        assert!(!svc
            .can_write_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
    }

    // Regression: access granted through a group must behave exactly like
    // direct membership. The MCP tool path once checked project_members
    // only, denying every group-granted user.
    #[tokio::test]
    async fn group_member_can_read_and_write() {
        let (pool, svc) = setup().await;
        put_user_in_group_on_project(&pool, PROJECT_A, "member").await;
        assert_eq!(
            svc.check_project_access(USER, PROJECT_A).await.unwrap(),
            ProjectAccess::Member
        );
        assert!(svc
            .can_read_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
        assert!(svc
            .can_write_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn group_viewer_reads_but_cannot_write() {
        let (pool, svc) = setup().await;
        put_user_in_group_on_project(&pool, PROJECT_A, "viewer").await;
        assert_eq!(
            svc.check_project_access(USER, PROJECT_A).await.unwrap(),
            ProjectAccess::Viewer
        );
        assert!(svc
            .can_read_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
        assert!(!svc
            .can_write_project(USER, PROJECT_A, "member")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn highest_role_wins_across_direct_and_group() {
        let (pool, svc) = setup().await;
        add_project_member(&pool, PROJECT_A, USER, "viewer", None)
            .await
            .unwrap();
        put_user_in_group_on_project(&pool, PROJECT_A, "member").await;
        assert_eq!(
            svc.check_project_access(USER, PROJECT_A).await.unwrap(),
            ProjectAccess::Member
        );
    }

    #[tokio::test]
    async fn membership_does_not_cross_projects() {
        let (pool, svc) = setup().await;
        add_project_member(&pool, PROJECT_A, USER, "member", None)
            .await
            .unwrap();
        assert_eq!(
            svc.check_project_access(USER, PROJECT_B).await.unwrap(),
            ProjectAccess::NoAccess
        );
    }

    // Regression: membership rows key on the project UUID. A slug must
    // never match them -- callers are required to resolve id-or-slug to
    // the UUID before checking. The project_auth middleware once passed
    // raw slugs through, denying every non-admin on slug-addressed routes.
    #[tokio::test]
    async fn slug_never_matches_membership_rows() {
        let (pool, svc) = setup().await;
        add_project_member(&pool, PROJECT_A, USER, "member", None)
            .await
            .unwrap();
        put_user_in_group_on_project(&pool, PROJECT_A, "member").await;
        assert_eq!(
            svc.check_project_access(USER, SLUG_A).await.unwrap(),
            ProjectAccess::NoAccess
        );
    }

    #[tokio::test]
    async fn admin_role_bypasses_membership() {
        let (_pool, svc) = setup().await;
        assert!(svc
            .can_read_project(USER, PROJECT_A, "admin")
            .await
            .unwrap());
        assert!(svc
            .can_write_project(USER, PROJECT_A, "admin")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn accessible_projects_unions_direct_and_group() {
        let (pool, svc) = setup().await;
        add_project_member(&pool, PROJECT_A, USER, "member", None)
            .await
            .unwrap();
        put_user_in_group_on_project(&pool, PROJECT_B, "viewer").await;

        let mut projects = svc.get_accessible_projects(USER, "member").await.unwrap();
        projects.sort();
        assert_eq!(projects, vec![PROJECT_A.to_string(), PROJECT_B.to_string()]);
    }

    #[tokio::test]
    async fn accessible_projects_empty_without_membership() {
        let (_pool, svc) = setup().await;
        let projects = svc.get_accessible_projects(USER, "member").await.unwrap();
        assert!(projects.is_empty());
    }

    #[tokio::test]
    async fn unscoped_token_does_not_restrict() {
        let (pool, svc) = setup().await;
        add_project_member(&pool, PROJECT_A, USER, "member", None)
            .await
            .unwrap();
        let access = svc
            .check_project_access_with_token(USER, PROJECT_A, None)
            .await
            .unwrap();
        assert_eq!(access, ProjectAccess::Member);
    }

    #[tokio::test]
    async fn empty_present_token_scope_denies_all() {
        let (pool, svc) = setup().await;
        add_project_member(&pool, PROJECT_A, USER, "member", None)
            .await
            .unwrap();
        let access = svc
            .check_project_access_with_token(USER, PROJECT_A, Some(&[]))
            .await
            .unwrap();
        assert_eq!(access, ProjectAccess::NoAccess);
    }

    #[tokio::test]
    async fn token_scope_blocks_out_of_scope_project() {
        let (pool, svc) = setup().await;
        add_project_member(&pool, PROJECT_A, USER, "member", None)
            .await
            .unwrap();
        let access = svc
            .check_project_access_with_token(USER, PROJECT_A, Some(&[PROJECT_B.to_string()]))
            .await
            .unwrap();
        assert_eq!(access, ProjectAccess::NoAccess);
    }

    #[tokio::test]
    async fn token_scope_in_scope_still_requires_membership() {
        let (_pool, svc) = setup().await;
        // Project is in token scope but the user has no membership.
        let access = svc
            .check_project_access_with_token(USER, PROJECT_A, Some(&[PROJECT_A.to_string()]))
            .await
            .unwrap();
        assert_eq!(access, ProjectAccess::NoAccess);
    }
}
