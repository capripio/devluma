// Typed IPC surface. Command and event names appear only in this file; UI code calls
// `ipc.*` / `events.*`. Every result and event payload is runtime-validated.
import { z } from "zod";
import {
  type WorktreeRequest,
  worktreeOverviewSchema,
  worktreePlanSchema,
  worktreeRemovalSchema,
  appInfoSchema,
  restorePointSchema,
  restorePointDatabaseOptionSchema,
  restorePointPreviewSchema,
  type CreateRestorePointRequest,
  suffixChangePlanSchema,
  type DomainSuffixChangeRequest,
  catalogViewSchema,
  installStartedSchema,
  operationProgressSchema,
  laravelLogSchema,
  captureStatusSchema,
  mailListSchema,
  mailMessageSchema,
  phpDebuggingSchema,
  projectExtensionsSchema,
  phpDetailsSchema,
  phpExtensionSchema,
  configAppliedSchema,
  configPreviewSchema,
  configViewSchema,
  type ConfigChange,
  type ConfigTarget,
  projectViewSchema,
  projectSetupPlanSchema,
  unaddedFolderSchema,
  type ProjectSetupRequest,
  webAppInfoSchema,
  appPlanSchema,
  appVersionsSchema,
  type WebApp,
  appStartedSchema,
  composerStatusSchema,
  nodeToolsSchema,
  type NodePackageManager,
  type AppProjectRequest,
  portStatusSchema,
  startAllSchema,
  stopAllSchema,
  operationStartedSchema,
  serviceDetailsSchema,
  appUpdateSchema,
  backupRecordSchema,
  catalogCheckSchema,
  certificateSchema,
  databaseServiceSchema,
  dbToolChoiceSchema,
  openedToolSchema,
  type DbTool,
  diagnosticsPreviewSchema,
  restorePlanSchema,
  setupStatusSchema,
  updateSettingsSchema,
  healthSchema,
  serviceVersionSchema,
  updateSchema,
  versionPlanSchema,
  frankenphpStatusSchema,
  laravelCliReleaseSchema,
  laravelCliStatusSchema,
  ngrokStatusSchema,
  shareInfoSchema,
  type ShareOptions,
  tunnelViewSchema,
  certificateViewSchema,
  hostsPlanSchema,
  hostsViewSchema,
  siteCheckSchema,
  sitePlanSchema,
  siteViewSchema,
  serviceStatusSchema,
  serviceViewSchema,
  startupStatusSchema,
  launchAtLoginSchema,
  preferencesViewSchema,
  storageUsageSchema,
  terminalOpenedSchema,
  type Preferences,
  switchPreviewSchema,
  type Architecture,
  type CreateServiceRequest,
  type HostsChangeRequest,
  type SiteRequest,
  type ServiceStatus,
  type SwitchRequest,
  type ChangeVersionRequest,
  type OperationProgress,
  type RestoreRequest,
} from "../../types/dto";
import {
  jobEventSchema,
  jobPreviewSchema,
  jobRunSchema,
  jobViewSchema,
  type JobRequest,
} from "../../types/dto";
import { getIpcAdapter, type Unlisten } from "./adapter";
import { AppError, toAppError } from "./errors";

async function call<S extends z.ZodType>(
  command: string,
  args: Record<string, unknown> | undefined,
  schema: S,
): Promise<z.infer<S>> {
  let raw: unknown;
  try {
    raw = await getIpcAdapter().invoke(command, args);
  } catch (error) {
    throw toAppError(error);
  }
  const parsed = schema.safeParse(raw);
  if (!parsed.success) {
    throw new AppError({
      code: "INTERNAL",
      message: `Devluma's backend returned an unexpected response for "${command}".`,
      recoverable: true,
    });
  }
  return parsed.data;
}

function subscribe<S extends z.ZodType>(
  event: string,
  schema: S,
  handler: (payload: z.infer<S>) => void,
): Promise<Unlisten> {
  return getIpcAdapter().listen(event, (payload) => {
    const parsed = schema.safeParse(payload);
    if (parsed.success) handler(parsed.data);
    else console.warn(`Ignored malformed "${event}" event`);
  });
}

export const ipc = {
  getAppInfo: () => call("get_app_info", undefined, appInfoSchema),
  getStartupStatus: () => call("get_startup_status", undefined, startupStatusSchema),
  listOperations: () => call("list_operations", undefined, z.array(operationProgressSchema)),
  cancelOperation: (operationId: string) => call("cancel_operation", { operationId }, z.null()),
  listPackages: () => call("list_packages", undefined, catalogViewSchema),
  installPackage: (request: { packageId: string; version: string; architecture: Architecture }) =>
    call("install_package", { request }, installStartedSchema),
  previewRuntimeSwitch: (request: SwitchRequest) =>
    call("preview_runtime_switch", { request }, switchPreviewSchema),
  applyRuntimeSwitch: (request: SwitchRequest) =>
    call("apply_runtime_switch", { request }, operationProgressSchema),
  getPhpDetails: (installationId: string) => call("get_php_details", { installationId }, phpDetailsSchema),
  createPhpIni: (installationId: string, template: "development" | "production") =>
    call("create_php_ini", { installationId, template }, phpDetailsSchema),
  getConfig: (target: ConfigTarget) => call("get_config", { target }, configViewSchema),
  previewConfigChange: (target: ConfigTarget, change: ConfigChange) =>
    call("preview_config_change", { target, change }, configPreviewSchema),
  applyConfigChange: (target: ConfigTarget, change: ConfigChange) =>
    call("apply_config_change", { target, change }, configAppliedSchema),
  readConfigBackup: (target: ConfigTarget, file: string, backupId: string) =>
    call("read_config_backup", { target, file, backupId }, z.string()),
  listProjects: () => call("list_projects", undefined, z.array(projectViewSchema)),
  /** What setting a project up would do. Changes nothing. */
  previewProjectSetup: (request: ProjectSetupRequest) =>
    call("preview_project_setup", { request }, projectSetupPlanSchema),
  startProjectSetup: (request: ProjectSetupRequest) =>
    call("start_project_setup", { request }, appStartedSchema),
  listWorktrees: (projectId: string) => call("list_worktrees", { projectId }, worktreeOverviewSchema),
  previewWorktree: (request: WorktreeRequest) => call("preview_worktree", { request }, worktreePlanSchema),
  setupWorktree: (request: WorktreeRequest) => call("setup_worktree", { request }, operationStartedSchema),
  previewWorktreeRemoval: (projectId: string) =>
    call("preview_worktree_removal", { projectId }, worktreeRemovalSchema),
  removeWorktree: (projectId: string, discardChanges: boolean) =>
    call("remove_worktree", { projectId, discardChanges }, operationStartedSchema),
  addFolderSites: (request: { folders: string[]; webServerServiceId: string; https: boolean }) =>
    call("add_folder_sites", { request }, operationStartedSchema),
  listUnaddedFolders: () => call("list_unadded_folders", undefined, z.array(unaddedFolderSchema)),
  listWebApps: () => call("list_apps", undefined, z.array(webAppInfoSchema)),
  /** Support is judged by `phpVersion`, else the project's PHP, else the default. */
  listAppVersions: (app: WebApp, projectId: string | null = null, phpVersion: string | null = null) =>
    call("list_app_versions", { app, projectId, phpVersion }, appVersionsSchema),
  previewAppProject: (request: AppProjectRequest) => call("preview_app_project", { request }, appPlanSchema),
  createAppProject: (request: AppProjectRequest) => call("create_app_project", { request }, appStartedSchema),
  getComposerStatus: (projectId: string) => call("get_composer_status", { projectId }, composerStatusSchema),
  runComposer: (projectId: string, action: "install" | "update") =>
    call("run_composer", { projectId, action }, z.string()),
  enableComposerExtensions: (projectId: string) =>
    call("enable_composer_extensions", { projectId }, z.null()),
  getNodeTools: (installationId: string) => call("get_node_tools", { installationId }, nodeToolsSchema),
  setNodeTools: (installationId: string, enabled: NodePackageManager[]) =>
    call("set_node_tools", { installationId, enabled }, nodeToolsSchema),
  setProjectServices: (projectId: string, serviceIds: string[]) =>
    call("set_project_services", { projectId, serviceIds }, z.null()),
  startProjectServices: (projectId: string) => call("start_project_services", { projectId }, startAllSchema),
  stopProjectServices: (projectId: string) => call("stop_project_services", { projectId }, stopAllSchema),
  restartProjectServices: (projectId: string) =>
    call("restart_project_services", { projectId }, startAllSchema),
  removeProject: (projectId: string) => call("remove_project", { projectId }, z.null()),
  openProjectFolder: (projectId: string) => call("open_project_folder", { projectId }, z.null()),
  openProjectTerminal: (projectId: string) =>
    call("open_project_terminal", { projectId }, terminalOpenedSchema),
  openTerminal: () => call("open_terminal", undefined, terminalOpenedSchema),
  listServices: () => call("list_services", undefined, z.array(serviceViewSchema)),
  createService: (request: CreateServiceRequest) =>
    call("create_service", { request }, operationStartedSchema),
  startService: (serviceId: string) => call("start_service", { serviceId }, operationStartedSchema),
  stopService: (serviceId: string) => call("stop_service", { serviceId }, operationStartedSchema),
  restartService: (serviceId: string) => call("restart_service", { serviceId }, operationStartedSchema),
  getServiceDetails: (serviceId: string) => call("get_service_details", { serviceId }, serviceDetailsSchema),
  listSites: () => call("list_sites", undefined, z.array(siteViewSchema)),
  previewSite: (request: SiteRequest) => call("preview_site", { request }, sitePlanSchema),
  applySite: (request: SiteRequest) => call("apply_site", { request }, operationStartedSchema),
  removeSite: (siteId: string) => call("remove_site", { siteId }, operationStartedSchema),
  // Project restore points (ADR 0022)
  listRestorePoints: (projectId: string) =>
    call("list_restore_points", { projectId }, z.array(restorePointSchema)),
  listRestorePointDatabases: (projectId: string) =>
    call("list_restore_point_databases", { projectId }, z.array(restorePointDatabaseOptionSchema)),
  createRestorePoint: (request: CreateRestorePointRequest) =>
    call("create_restore_point", { request }, operationStartedSchema),
  previewRestorePoint: (restorePointId: string) =>
    call("preview_restore_point", { restorePointId }, restorePointPreviewSchema),
  restoreRestorePoint: (restorePointId: string, confirm: boolean) =>
    call("restore_restore_point", { restorePointId, confirm }, operationStartedSchema),
  deleteRestorePoint: (restorePointId: string) => call("delete_restore_point", { restorePointId }, z.null()),
  previewDomainSuffixChange: (from: string, to: string) =>
    call("preview_domain_suffix_change", { from, to }, suffixChangePlanSchema),
  changeDomainSuffix: (request: DomainSuffixChangeRequest) =>
    call("change_domain_suffix", { request }, operationStartedSchema),
  checkSite: (siteId: string) => call("check_site", { siteId }, siteCheckSchema),
  openServiceUi: (serviceId: string) => call("open_service_ui", { serviceId }, z.string()),
  openSite: (siteId: string) => call("open_site", { siteId }, z.string()),
  getSetupStatus: () => call("get_setup_status", undefined, setupStatusSchema),
  chooseStorage: (folder: string | null) =>
    call("choose_storage", { folder }, z.object({ restartNeeded: z.boolean() })),
  runSetup: (plan: {
    items: { packageId: string; version: string }[];
    nodePackageManagers?: NodePackageManager[];
    trustCertificate?: boolean;
  }) => call("run_setup", { plan }, z.object({ operationId: z.string() })),
  completeSetup: () => call("complete_setup", undefined, z.null()),
  restartApp: () => call("restart_app", undefined, z.null()),
  reopenSetup: () => call("reopen_setup", undefined, z.null()),
  getUpdateSettings: () => call("get_update_settings", undefined, updateSettingsSchema),
  setUpdateUrls: (appUrl: string, catalogUrl: string) =>
    call("set_update_urls", { appUrl, catalogUrl }, updateSettingsSchema),
  checkCatalogUpdate: () => call("check_catalog_update", undefined, catalogCheckSchema),
  checkAppUpdate: () => call("check_app_update", undefined, appUpdateSchema),
  installAppUpdate: () => call("install_app_update", undefined, z.null()),
  previewDiagnostics: (maskPaths: boolean) =>
    call("preview_diagnostics", { maskPaths }, diagnosticsPreviewSchema),
  exportDiagnostics: (maskPaths: boolean) => call("export_diagnostics", { maskPaths }, z.string()),
  openDiagnosticsFolder: () => call("open_diagnostics_folder", undefined, z.null()),
  previewUninstall: (installationId: string) =>
    call("preview_uninstall", { installationId }, versionPlanSchema),
  listUpdates: () => call("list_updates", undefined, z.array(updateSchema)),
  installUpdates: () => call("install_updates", undefined, operationStartedSchema),
  listServiceVersions: (serviceId: string) =>
    call("list_service_versions", { serviceId }, z.array(serviceVersionSchema)),
  switchServiceVersion: (serviceId: string, installationId: string) =>
    call("switch_service_version", { serviceId, installationId }, operationStartedSchema),
  getHealth: () => call("get_health", undefined, healthSchema),
  changeVersion: (request: ChangeVersionRequest) =>
    call("change_version", { request }, operationStartedSchema),
  uninstallPackage: (installationId: string) => call("uninstall_package", { installationId }, z.unknown()),
  setServicePorts: (serviceId: string, port: number, adminPort: number | null) =>
    call("set_service_ports", { serviceId, port, adminPort }, z.unknown()),
  checkPort: (port: number) => call("check_port", { port }, portStatusSchema),
  listDatabaseServices: () => call("list_database_services", undefined, z.array(databaseServiceSchema)),
  listDatabases: (serviceId: string) => call("list_databases", { serviceId }, z.array(z.string())),
  createDatabase: (serviceId: string, name: string) => call("create_database", { serviceId, name }, z.null()),
  listDatabaseBackups: () => call("list_database_backups", undefined, z.array(backupRecordSchema)),
  backupDatabase: (serviceId: string, database: string) =>
    call("backup_database", { serviceId, database }, backupRecordSchema),
  snapshotDatabase: (serviceId: string) => call("snapshot_database", { serviceId }, backupRecordSchema),
  previewRestore: (request: RestoreRequest) => call("preview_restore", { request }, restorePlanSchema),
  restoreDatabase: (request: RestoreRequest) => call("restore_database", { request }, restorePlanSchema),
  listDbTools: () => call("list_db_tools", undefined, z.array(dbToolChoiceSchema)),
  openDbTool: (tool: DbTool, serviceId: string) =>
    call("open_db_tool", { tool, serviceId }, openedToolSchema),
  getFrankenphpStatus: () => call("get_frankenphp_status", undefined, frankenphpStatusSchema),
  setFrankenphpPath: (path: string) => call("set_frankenphp_path", { path }, frankenphpStatusSchema),
  removeFrankenphp: () => call("remove_frankenphp", undefined, frankenphpStatusSchema),
  // Extensions PHP's Windows builds don't include (ADR 0031)
  listPhpExtensions: (installationId: string) =>
    call("list_php_extensions", { installationId }, z.array(phpExtensionSchema)),
  installPhpExtension: (installationId: string, extension: string) =>
    call("install_php_extension", { installationId, extension }, operationStartedSchema),
  removePhpExtension: (installationId: string, extension: string) =>
    call("remove_php_extension", { installationId, extension }, operationStartedSchema),
  getProjectExtensions: (projectId: string) =>
    call("get_project_extensions", { projectId }, projectExtensionsSchema),
  enablePhpExtension: (installationId: string, extension: string) =>
    call("enable_php_extension", { installationId, extension }, operationStartedSchema),
  getLaravelLog: (projectId: string) => call("get_laravel_log", { projectId }, laravelLogSchema),
  clearLaravelLog: (projectId: string, file: string) =>
    call("clear_laravel_log", { projectId, file }, z.null()),
  listMail: (serviceId: string) => call("list_mail", { serviceId }, mailListSchema),
  getMail: (serviceId: string, messageId: string) =>
    call("get_mail", { serviceId, messageId }, mailMessageSchema),
  deleteMail: (serviceId: string, messageIds: string[]) =>
    call("delete_mail", { serviceId, messageIds }, z.null()),
  saveMailAttachment: (serviceId: string, messageId: string, partId: string) =>
    call("save_mail_attachment", { serviceId, messageId, partId }, z.string()),
  // Dumps, queries and other events of PHP projects (ADR 0033)
  getCapture: (after: number) => call("get_capture", { after }, captureStatusSchema),
  setCapture: (enabled: boolean) => call("set_capture", { enabled }, operationStartedSchema),
  clearCapture: () => call("clear_capture", undefined, z.null()),
  // Xdebug for requests that ask for it (ADR 0032)
  getPhpDebugging: (installationId: string) =>
    call("get_php_debugging", { installationId }, phpDebuggingSchema),
  setPhpDebugging: (installationId: string, enabled: boolean) =>
    call("set_php_debugging", { installationId, enabled }, operationStartedSchema),
  getLaravelCliStatus: (refresh = false) =>
    call("get_laravel_cli_status", { refresh }, laravelCliStatusSchema),
  listLaravelCliVersions: () =>
    call("list_laravel_cli_versions", undefined, z.array(laravelCliReleaseSchema)),
  /** `null` = the latest release. */
  updateLaravelCli: (version: string | null = null) =>
    call("update_laravel_cli", { version }, operationStartedSchema),
  downloadFrankenphp: () => call("download_frankenphp", undefined, operationStartedSchema),
  getNgrokStatus: () => call("get_ngrok_status", undefined, ngrokStatusSchema),
  setNgrokPath: (path: string) => call("set_ngrok_path", { path }, ngrokStatusSchema),
  setNgrokToken: (token: string) => call("set_ngrok_token", { token }, ngrokStatusSchema),
  removeNgrokToken: () => call("remove_ngrok_token", undefined, ngrokStatusSchema),
  listTunnels: () => call("list_tunnels", undefined, z.array(tunnelViewSchema)),
  getShareInfo: (siteId: string) => call("get_share_info", { siteId }, shareInfoSchema),
  startTunnel: (siteId: string, options: ShareOptions) =>
    call("start_tunnel", { siteId, options }, tunnelViewSchema),
  stopTunnel: (siteId: string) => call("stop_tunnel", { siteId }, z.null()),
  listCertificates: () => call("list_certificates", undefined, z.array(certificateViewSchema)),
  createLocalCa: () => call("create_local_ca", undefined, certificateSchema),
  createDevCertificate: (domains: string[]) => call("create_dev_certificate", { domains }, certificateSchema),
  trustLocalCa: () => call("trust_certificate", undefined, certificateSchema),
  removeLocalCaTrust: () => call("remove_certificate_trust", undefined, certificateSchema),
  renewCertificate: (certificateId: string) =>
    call("renew_certificate", { certificateId }, certificateSchema),
  deleteCertificate: (certificateId: string) => call("delete_certificate", { certificateId }, z.null()),
  getHosts: () => call("get_hosts", undefined, hostsViewSchema),
  previewHostsChange: (request: HostsChangeRequest) =>
    call("preview_hosts_change", { request }, hostsPlanSchema),
  applyHostsChange: (request: HostsChangeRequest) =>
    call("apply_hosts_change", { request }, operationStartedSchema),
  removeService: (serviceId: string) =>
    call("remove_service", { serviceId }, z.object({ keptDataPath: z.string().nullable() })),
  getPreferences: () => call("get_preferences", undefined, preferencesViewSchema),
  setPreferences: (preferences: Preferences) =>
    call("set_preferences", { preferences }, preferencesViewSchema),
  setLaunchAtLogin: (enabled: boolean) => call("set_launch_at_login", { enabled }, launchAtLoginSchema),
  getStorageUsage: () => call("get_storage_usage", undefined, storageUsageSchema),
  openStorageFolder: (key: string) => call("open_storage_folder", { key }, z.null()),
  // Scheduler (ADR 0017)
  listScheduledJobs: () => call("list_scheduled_jobs", undefined, z.array(jobViewSchema)),
  previewScheduledJob: (request: JobRequest) => call("preview_scheduled_job", { request }, jobPreviewSchema),
  saveScheduledJob: (request: JobRequest) => call("save_scheduled_job", { request }, jobViewSchema),
  setScheduledJobEnabled: (jobId: string, enabled: boolean) =>
    call("set_scheduled_job_enabled", { jobId, enabled }, jobViewSchema),
  runScheduledJobNow: (jobId: string) => call("run_scheduled_job_now", { jobId }, jobRunSchema),
  stopScheduledJobRun: (jobId: string) => call("stop_scheduled_job_run", { jobId }, z.null()),
  deleteScheduledJob: (jobId: string) => call("delete_scheduled_job", { jobId }, z.null()),
  listScheduledJobRuns: (jobId: string) => call("list_scheduled_job_runs", { jobId }, z.array(jobRunSchema)),
  getScheduledJobRunLog: (jobId: string, runId: string) =>
    call("get_scheduled_job_run_log", { jobId, runId }, z.string()),
  // Closing and quitting (`lifecycle.rs`).
  registerCloseHandler: () => call("register_close_handler", undefined, z.null()),
  hideMainWindow: () => call("hide_main_window", undefined, z.null()),
  quitApp: () => call("quit_app", undefined, z.null()),
  quitAppNow: () => call("quit_app_now", undefined, z.null()),
};

export const events = {
  onOperationProgress: (handler: (progress: OperationProgress) => void) =>
    subscribe("operation://progress", operationProgressSchema, handler),
  onServiceState: (handler: (status: ServiceStatus) => void) =>
    subscribe("service://state", serviceStatusSchema, handler),
  onScheduledJob: (handler: (event: { jobId: string }) => void) =>
    subscribe("scheduler://job", jobEventSchema, handler),
  /** The window's close button was clicked and the choice is "ask". */
  onCloseRequested: (handler: () => void) => subscribe("app://close-requested", z.null(), handler),
  /** Quit was chosen (close button, remembered choice, or the tray menu). */
  onQuitRequested: (handler: () => void) => subscribe("app://quit-requested", z.null(), handler),
};

export { AppError } from "./errors";
export { setNativeWindowTheme } from "./adapter";
export type { ErrorCode } from "./errors";
