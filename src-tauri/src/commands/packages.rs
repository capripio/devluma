use serde::Serialize;
use tauri::State;

use super::with_db;
use crate::domain::catalog::{
    Architecture, Catalog, CatalogIssue, Category, IntegrityPolicy, License, version_row_id,
};
use crate::error::IpcResult;
use crate::persistence::installations::{self, InstallStatus, Installation};
use crate::services::install::{InstallRequest, InstallStarted, install_dir};
use crate::services::versions::{self, ChangeRequest, ChangeStarted, VersionPlan};
use crate::state::AppState;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogView {
    pub catalog_version: String,
    pub packages_dir: String,
    pub packages: Vec<PackageView>,
    pub issues: Vec<CatalogIssue>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageView {
    pub id: String,
    pub display_name: String,
    pub category: Category,
    pub description: Option<String>,
    pub publisher: String,
    pub homepage_url: Option<String>,
    pub license: License,
    pub support_policy_url: Option<String>,
    pub versions: Vec<VersionView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionView {
    /// Matches `targetId` of this version's install operations.
    pub key: String,
    pub version: String,
    pub architecture: Architecture,
    pub size_bytes: u64,
    pub source_url: String,
    pub source_host: String,
    pub integrity_policy: IntegrityPolicy,
    pub sha256: String,
    pub dependencies: Vec<String>,
    pub conflicts: Vec<String>,
    pub release_date: Option<String>,
    pub end_of_life_date: Option<String>,
    /// The newer version that replaces this one, if any (catalog `supersededBy`).
    pub superseded_by: Option<String>,
    pub install_path: String,
    /// Why this version can't be installed right now, if it can't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installation: Option<InstallationView>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallationView {
    pub id: String,
    pub status: InstallStatus,
    pub install_path: String,
    pub is_global_default: bool,
    pub installed_at: Option<String>,
}

fn build_view(catalog: &Catalog, state: &AppState, installed: &[Installation]) -> CatalogView {
    let packages = catalog
        .packages
        .iter()
        .map(|p| {
            let m = &p.manifest;
            let mut versions: Vec<VersionView> = release_installs(&m.id, p, installed);
            versions.extend(p
                .versions
                .iter()
                .map(|v| {
                    let key = version_row_id(&m.id, &v.version, v.architecture);
                    let installation = installed.iter().find(|i| i.package_version_id == key).map(|i| InstallationView {
                        id: i.id.clone(),
                        status: i.status,
                        install_path: i.install_path.clone(),
                        is_global_default: i.is_global_default,
                        installed_at: i.installed_at.clone(),
                    });
                    let unavailable_reason = if let Some(newer) = &v.superseded_by {
                        Some(format!("Replaced by {newer}, which fixes bugs and security issues."))
                    } else if !v.architecture.runs_on_host() {
                        Some(format!("Built for {}; this computer can't run it.", v.architecture.as_str()))
                    } else if v.integrity.policy == IntegrityPolicy::Sha256AndSignature {
                        Some("Requires publisher-signature verification, which isn't available in this build.".into())
                    } else {
                        None
                    };
                    VersionView {
                        key: key.clone(),
                        version: v.version.clone(),
                        architecture: v.architecture,
                        size_bytes: v.source.size_bytes,
                        source_url: v.source.url.clone(),
                        source_host: url::Url::parse(&v.source.url)
                            .ok()
                            .and_then(|u| u.host_str().map(str::to_owned))
                            .unwrap_or_default(),
                        integrity_policy: v.integrity.policy,
                        sha256: v.integrity.sha256.clone(),
                        dependencies: v.dependencies.clone(),
                        conflicts: v.conflicts.clone(),
                        release_date: v.release_date.clone(),
                        end_of_life_date: v.end_of_life_date.clone(),
                        superseded_by: v.superseded_by.clone(),
                        install_path: install_dir(&state.paths, &m.id, &v.version, v.architecture)
                            .display()
                            .to_string(),
                        unavailable_reason,
                        installation,
                    }
                }));
            PackageView {
                id: m.id.clone(),
                display_name: m.display_name.clone(),
                category: m.category,
                description: m.description.clone(),
                publisher: m.publisher.clone(),
                homepage_url: m.homepage_url.clone(),
                license: m.license.clone(),
                support_policy_url: m.support_policy_url.clone(),
                versions,
            }
        })
        .collect();
    CatalogView {
        catalog_version: catalog.catalog_version.clone(),
        packages_dir: state.paths.packages.display().to_string(),
        packages,
        issues: catalog.issues.clone(),
    }
}

/// Laravel CLI versions installed from Laravel's releases (`services::laravel_cli`) that the
/// catalog doesn't list, newest first. They're listed only while installed: they can be made
/// the default or uninstalled, never installed again from here.
fn release_installs(
    package_id: &str,
    pkg: &crate::domain::catalog::CatalogPackage,
    installed: &[Installation],
) -> Vec<VersionView> {
    let mut rows: Vec<(Vec<u64>, VersionView)> = installed
        .iter()
        .filter(|i| i.status == InstallStatus::Installed)
        .filter_map(|i| {
            let r = crate::services::laravel_cli::release_install(i)?;
            if i.package_id != package_id
                || pkg.versions.iter().any(|v| {
                    version_row_id(package_id, &v.version, v.architecture) == i.package_version_id
                })
            {
                return None;
            }
            let view = VersionView {
                key: i.package_version_id.clone(),
                version: r.version.clone(),
                architecture: Architecture::X64,
                size_bytes: r.size_bytes,
                source_host: url::Url::parse(&r.source_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
                    .unwrap_or_default(),
                source_url: r.source_url,
                integrity_policy: IntegrityPolicy::Sha256Required,
                sha256: r.sha256,
                dependencies: Vec::new(),
                conflicts: Vec::new(),
                release_date: r.published,
                end_of_life_date: None,
                superseded_by: None,
                install_path: i.install_path.clone(),
                unavailable_reason: None,
                installation: Some(InstallationView {
                    id: i.id.clone(),
                    status: i.status,
                    install_path: i.install_path.clone(),
                    is_global_default: i.is_global_default,
                    installed_at: i.installed_at.clone(),
                }),
            };
            Some((crate::services::composer::version_key(&r.version), view))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.into_iter().map(|(_, v)| v).collect()
}

/// Catalog entries merged with what's installed.
#[tauri::command]
pub async fn list_packages(state: State<'_, AppState>) -> IpcResult<CatalogView> {
    let installed = with_db(&state, |db| db.read(installations::list)).await?;
    // Removed rows are history, not state.
    let installed: Vec<_> = installed
        .into_iter()
        .filter(|i| i.status != InstallStatus::Removed)
        .collect();
    Ok(build_view(&state.catalog, &state, &installed))
}

/// Starts an install and returns its operation id immediately; progress arrives via
/// `operation://progress`.
#[tauri::command]
pub async fn install_package(
    state: State<'_, AppState>,
    request: InstallRequest,
) -> IpcResult<InstallStarted> {
    let ctx = state.install_context()?;
    let installs = state.installs.clone();
    let (started, _handle) = installs.start(ctx, request)?;
    Ok(started)
}

/// What uses a version, what uninstalling it would do, and the versions it can be switched to.
#[tauri::command]
pub async fn preview_uninstall(
    state: State<'_, AppState>,
    installation_id: String,
) -> IpcResult<VersionPlan> {
    let (db, catalog) = (state.db()?, std::sync::Arc::clone(&state.catalog));
    super::blocking(move || versions::preview(&db, &catalog, &installation_id)).await
}

/// Moves everything that uses a version to another one (installed first if needed), then
/// removes the old one if asked. Runs in the background; returns the operation id.
#[tauri::command]
pub async fn change_version(
    state: State<'_, AppState>,
    request: ChangeRequest,
) -> IpcResult<ChangeStarted> {
    let ctx = state.install_context()?;
    let (started, _handle) = state.versions()?.start(ctx, request)?;
    Ok(started)
}

/// Deletes a version's package folder. Data folders, projects and backups are kept.
#[tauri::command]
pub async fn uninstall_package(
    state: State<'_, AppState>,
    installation_id: String,
) -> IpcResult<crate::persistence::operations::Operation> {
    let (db, sink, paths) = (state.db()?, state.sink(), state.paths.clone());
    super::blocking(move || {
        crate::services::uninstall::uninstall(
            &db,
            sink.as_ref(),
            &paths.packages,
            &paths.staging,
            &installation_id,
        )
    })
    .await
}

/// Installed versions that the catalog has a replacement for.
#[tauri::command]
pub async fn list_updates(
    state: State<'_, AppState>,
) -> IpcResult<Vec<crate::services::update_all::Update>> {
    let (db, catalog) = (state.db()?, std::sync::Arc::clone(&state.catalog));
    super::blocking(move || crate::services::update_all::available(&db, &catalog)).await
}

/// Installs them all, one at a time, stopping at the first failure.
#[tauri::command]
pub async fn install_updates(state: State<'_, AppState>) -> IpcResult<ChangeStarted> {
    let ctx = state.install_context()?;
    let (versions, tasks) = (state.versions()?, std::sync::Arc::clone(&state.tasks));
    let (operation_id, _handle) = crate::services::update_all::start(versions, tasks, ctx)?;
    Ok(ChangeStarted { operation_id })
}
