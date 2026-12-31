// Shared DTOs. Schemas validate payloads crossing the IPC boundary; types are inferred
// from them so the two never drift. Field names match the Rust `serde(rename_all = "camelCase")`.
import { z } from "zod";

export const appInfoSchema = z.object({
  name: z.string(),
  version: z.string(),
  os: z.string(),
  arch: z.string(),
  debugBuild: z.boolean(),
  /** The command-line program, if it's next to the app. */
  cliPath: z.string().nullish(),
});
export type AppInfo = z.infer<typeof appInfoSchema>;

export const OPERATION_STATUSES = [
  "queued",
  "running",
  "succeeded",
  "failed",
  "cancelled",
  "needs_recovery",
] as const;
export type OperationStatus = (typeof OPERATION_STATUSES)[number];

// schema.md §7 `OperationProgress`, extended with type and timestamps. Used both as the
// `operation://progress` payload and as a `list_operations` item (`services/journal.rs`).
export const operationProgressSchema = z.object({
  operationId: z.string().min(1),
  operationType: z.string(),
  targetId: z.string().optional(),
  status: z.enum(OPERATION_STATUSES),
  phase: z.string().optional(),
  current: z.number().int().nonnegative().optional(),
  total: z.number().int().positive().optional(),
  safeMessage: z.string().optional(),
  errorCode: z.string().optional(),
  startedAt: z.string(),
  finishedAt: z.string().optional(),
});
export type OperationProgress = z.infer<typeof operationProgressSchema>;

const ipcErrorShape = z.object({
  code: z.string(),
  message: z.string(),
  recoverable: z.boolean(),
});

// `state.rs` `StartupStatus`.
export const startupStatusSchema = z.object({
  state: z.enum(["ready", "recovery_required"]),
  dataDir: z.string(),
  databasePath: z.string(),
  backupsDir: z.string(),
  /** New projects are created here (`<root>\www`). */
  projectsDir: z.string(),
  error: ipcErrorShape.optional(),
  recovery: z
    .object({
      operationsNeedingRecovery: z.number().int().nonnegative(),
      installationsMarkedBroken: z.number().int().nonnegative(),
      servicesMarkedUnknown: z.number().int().nonnegative(),
    })
    .optional(),
  migrationBackupPath: z.string().optional(),
});
export type StartupStatus = z.infer<typeof startupStatusSchema>;

// trd.md §7 service supervisor states.
export const SERVICE_STATES = [
  "not_installed",
  "stopped",
  "starting",
  "running",
  "degraded",
  "stopping",
  "failed",
  "unknown",
] as const;
export type ServiceState = (typeof SERVICE_STATES)[number];

// `commands/packages.rs` `CatalogView`.
export const PACKAGE_CATEGORIES = [
  "runtime",
  "web_server",
  "database",
  "cache",
  "mail",
  "tunnel",
  "tool",
  "application",
] as const;
export type PackageCategory = (typeof PACKAGE_CATEGORIES)[number];

export const ARCHITECTURES = ["x64", "arm64", "any"] as const;
export type Architecture = (typeof ARCHITECTURES)[number];

export const INSTALL_STATUSES = ["installing", "installed", "broken", "uninstalling", "removed"] as const;
export type InstallStatus = (typeof INSTALL_STATUSES)[number];

const versionViewSchema = z.object({
  key: z.string(),
  version: z.string(),
  architecture: z.enum(ARCHITECTURES),
  sizeBytes: z.number().int().positive(),
  sourceUrl: z.string(),
  sourceHost: z.string(),
  integrityPolicy: z.enum(["sha256-required", "sha256+signature"]),
  sha256: z.string(),
  dependencies: z.array(z.string()),
  conflicts: z.array(z.string()),
  releaseDate: z.string().nullable(),
  endOfLifeDate: z.string().nullable(),
  /** A newer release that replaces this one (catalog `supersededBy`); new installs are refused. */
  supersededBy: z.string().nullable(),
  installPath: z.string(),
  unavailableReason: z.string().optional(),
  installation: z
    .object({
      id: z.string(),
      status: z.enum(INSTALL_STATUSES),
      installPath: z.string(),
      isGlobalDefault: z.boolean(),
      installedAt: z.string().nullable(),
    })
    .optional(),
});
export type VersionView = z.infer<typeof versionViewSchema>;

const packageViewSchema = z.object({
  id: z.string(),
  displayName: z.string(),
  category: z.enum(PACKAGE_CATEGORIES),
  description: z.string().nullable(),
  publisher: z.string(),
  homepageUrl: z.string().nullable(),
  license: z.object({ id: z.string(), url: z.string().nullable().optional() }),
  supportPolicyUrl: z.string().nullable(),
  versions: z.array(versionViewSchema),
});
export type PackageView = z.infer<typeof packageViewSchema>;

export const catalogViewSchema = z.object({
  catalogVersion: z.string(),
  packagesDir: z.string(),
  packages: z.array(packageViewSchema),
  issues: z.array(
    z.object({
      packageId: z.string().optional(),
      version: z.string().optional(),
      message: z.string(),
    }),
  ),
});
export type CatalogView = z.infer<typeof catalogViewSchema>;

export const installStartedSchema = z.object({ operationId: z.string() });

// `services/runtime.rs`.
export const selectionSchema = z.object({
  installationId: z.string(),
  version: z.string(),
  installPath: z.string(),
  source: z.enum(["project_pin", "project_file", "global_default"]),
});
export type Selection = z.infer<typeof selectionSchema>;

export const switchPreviewSchema = z.object({
  scope: z.enum(["global", "project"]),
  packageId: z.string(),
  packageName: z.string(),
  projectName: z.string().optional(),
  current: selectionSchema.nullable(),
  target: selectionSchema.nullable(),
  changes: z.array(z.string()),
  unchanged: z.array(z.string()),
  noOp: z.boolean(),
});
export type SwitchPreview = z.infer<typeof switchPreviewSchema>;

export interface SwitchRequest {
  packageId: string;
  scope: "global" | "project";
  projectId?: string;
  /** Omit with scope "project" to stop pinning (follow the default). */
  installationId?: string;
}

// `services/php.rs` `PhpDetails`.
export const phpDetailsSchema = z.object({
  installPath: z.string(),
  iniPath: z.string(),
  iniExists: z.boolean(),
  availableTemplates: z.array(z.enum(["development", "production"])),
  extensionDir: z.string(),
  loadedModules: z.array(z.string()),
  availableExtensions: z.array(z.string()),
  startupWarnings: z.array(z.string()),
});
export type PhpDetails = z.infer<typeof phpDetailsSchema>;

// `services/config.rs` + `domain/config_settings.rs` (ADR 0018).
const choiceOptionSchema = z.object({ value: z.string(), label: z.string() });
export const settingKindSchema = z.discriminatedUnion("type", [
  z.object({ type: z.literal("size"), min: z.number(), max: z.number(), unlimited: z.string().nullable() }),
  z.object({
    type: z.literal("integer"),
    min: z.number(),
    max: z.number(),
    unit: z.string(),
    special: z.object({ value: z.number(), label: z.string() }).nullable(),
  }),
  z.object({ type: z.literal("toggle") }),
  z.object({ type: z.literal("choice"), options: z.array(choiceOptionSchema) }),
  z.object({ type: z.literal("timezone") }),
]);
export type SettingKind = z.infer<typeof settingKindSchema>;

export const settingViewSchema = z.object({
  key: z.string(),
  label: z.string(),
  help: z.string(),
  group: z.string(),
  kind: settingKindSchema,
  /** Canonical value the tool uses when unset; `null` when it depends on the machine. */
  default: z.string().nullable(),
  defaultLabel: z.string().nullable(),
  /** `null`: not set (the default applies), or not readable — then `raw` holds the text. */
  value: z.string().nullable(),
  raw: z.string().nullable(),
});
export type SettingView = z.infer<typeof settingViewSchema>;

export const configFileSchema = z.object({
  key: z.string(),
  label: z.string(),
  path: z.string(),
  editable: z.boolean(),
  readOnlyReason: z.string().nullable(),
  language: z.string(),
  note: z.string(),
  text: z.string().nullable(),
  hash: z.string(),
  backups: z.array(z.object({ id: z.string(), createdAt: z.string() })),
});
export type ConfigFile = z.infer<typeof configFileSchema>;

const appliesSchema = z.enum(["reload", "restart"]);
export const configViewSchema = z.object({
  settings: z.array(settingViewSchema),
  settingsFile: z.string().nullable(),
  settingsUnavailable: z.string().nullable(),
  applies: appliesSchema.nullable(),
  extensions: z.array(z.object({ name: z.string(), enabled: z.boolean() })).nullable(),
  files: z.array(configFileSchema),
});
export type ConfigView = z.infer<typeof configViewSchema>;

export const configPreviewSchema = z.object({
  path: z.string(),
  diff: z.string(),
  check: z.string(),
  applies: appliesSchema,
});
export type ConfigPreview = z.infer<typeof configPreviewSchema>;

export const configAppliedSchema = z.object({
  message: z.string(),
  warnings: z.array(z.string()),
  restart: z.array(z.object({ serviceId: z.string(), name: z.string() })),
  view: configViewSchema,
});
export type ConfigApplied = z.infer<typeof configAppliedSchema>;

export type ConfigTarget = { kind: "php"; installationId: string } | { kind: "service"; serviceId: string };

export type ConfigChange =
  | {
      kind: "settings";
      /** Changed settings only; `null` = back to the default. */
      values: Record<string, string | null>;
      extensions: Record<string, boolean>;
    }
  | { kind: "file"; file: string; text: string; baseHash: string };

// `commands/projects.rs` `ProjectView`.
export const projectSchema = z.object({
  id: z.string(),
  name: z.string(),
  rootPath: z.string(),
  projectType: z.string().nullable(),
  localDomain: z.string().nullable(),
  notes: z.string().nullable(),
  isFavorite: z.boolean(),
  createdAt: z.string(),
  updatedAt: z.string(),
  lastOpenedAt: z.string().nullable(),
});
export type Project = z.infer<typeof projectSchema>;
export const projectViewSchema = projectSchema.extend({
  detection: z.object({
    kind: z.string().nullable(),
    label: z.string(),
    suggestedDocumentRoot: z.string(),
    virtualEnvScripts: z.string().nullable(),
    /** The folder exists and is empty: a web app can be installed into it. */
    empty: z.boolean().optional(),
    /** `package.json` scripts Devluma can run as a site's app, with their commands. */
    nodeScripts: z.record(z.string(), z.string()).default({}),
    /** Laravel Reverb is installed (ADR 0035). */
    reverb: z.boolean().default(false),
    /** Laravel Octane is installed (ADR 0036). */
    octane: z.boolean().default(false),
  }),
  runtimes: z.array(
    z.object({
      packageId: z.string(),
      packageName: z.string(),
      effective: selectionSchema.nullable(),
      /** A version file asks for this, but no installed version matches it. */
      unmetFile: z.object({ file: z.string(), version: z.string() }).nullable().optional(),
    }),
  ),
  /** Services the user chose for the project. */
  serviceIds: z.array(z.string()),
  /** What "Start all" starts: the chosen services plus what the project's sites need. */
  startServiceIds: z.array(z.string()),
});
export type ProjectView = z.infer<typeof projectViewSchema>;

// `services/projects.rs` `StartAll`.
const serviceOperationSchema = z.object({ serviceName: z.string(), operationId: z.string() });
const serviceProblemSchema = z.object({ serviceName: z.string(), message: z.string() });
export const startAllSchema = z.object({
  started: z.array(serviceOperationSchema),
  /** "Restart all" only. */
  restarted: z.array(serviceOperationSchema),
  alreadyRunning: z.array(z.string()),
  notStarted: z.array(serviceProblemSchema),
});
export type StartAll = z.infer<typeof startAllSchema>;

// `services/projects.rs` `StopAll`.
export const stopAllSchema = z.object({
  stopping: z.array(serviceOperationSchema),
  alreadyStopped: z.array(z.string()),
  notStopped: z.array(serviceProblemSchema),
});
export type StopAll = z.infer<typeof stopAllSchema>;

/** `services/projects.rs` `SiteOptions`: a site created together with a new project. */
export interface NewSiteOptions {
  domain: string;
  webServerServiceId: string;
  https: boolean;
  /** Folder the site serves, relative to the project folder ("public"). Empty = detected. */
  webRoot?: string;
}

// `services/apps.rs` (ADR 0020).
export const WEB_APPS = ["wordpress", "laravel", "symfony"] as const;
export type WebApp = (typeof WEB_APPS)[number];
export const webAppInfoSchema = z.object({
  app: z.enum(WEB_APPS),
  label: z.string(),
  needsComposer: z.boolean(),
  minPhp: z.string(),
  phpExtensions: z.array(z.string()),
  usesDatabase: z.boolean(),
});
export type WebAppInfo = z.infer<typeof webAppInfoSchema>;
export interface AppProjectRequest {
  name: string;
  folder: string;
  app: WebApp;
  serviceIds: string[];
  site?: NewSiteOptions;
  databaseServiceId?: string;
  /** WordPress: a catalog version ("7.1.4"); Symfony: a release line ("7.4.*"). Not for Laravel. */
  version?: string;
  /** Install into this existing (empty) project instead of a new one. */
  projectId?: string;
  /** Laravel: what `laravel new` sets up. */
  laravel?: LaravelOptions;
}
export const STARTER_KITS = ["none", "react", "vue", "svelte", "livewire"] as const;
export type StarterKit = (typeof STARTER_KITS)[number];
export interface LaravelOptions {
  starterKit: StarterKit;
  testing: "pest" | "phpunit";
  /** Laravel Boost (AI coding guidelines and an MCP server for the project). */
  boost: boolean;
}
export const appVersionsSchema = z.object({
  app: z.enum(WEB_APPS),
  versions: z.array(
    z.object({
      value: z.string(),
      label: z.string(),
      latest: z.string(),
      minPhp: z.string().nullable(),
      supported: z.boolean(),
    }),
  ),
  source: z.string(),
  unavailable: z.string().nullable(),
});
export type AppVersions = z.infer<typeof appVersionsSchema>;
export const appPlanSchema = z.object({
  app: z.enum(WEB_APPS),
  label: z.string(),
  targetPath: z.string(),
  phpVersion: z.string().nullable(),
  downloads: z.array(z.string()),
  enableExtensions: z.array(z.string()),
  databaseName: z.string().nullable(),
  steps: z.array(z.string()),
  blocked: z.string().nullable(),
  /** The tool to install first, when that's why it's blocked (the Laravel CLI). */
  missingTool: z.object({ packageId: z.string(), version: z.string(), label: z.string() }).nullable(),
});
export type AppPlan = z.infer<typeof appPlanSchema>;
export const appStartedSchema = z.object({ operationId: z.string(), projectId: z.string() });

// `services/project_wizard.rs`: the Add project wizard (ADR 0025).
export const PROJECT_KINDS = ["wordpress", "laravel", "symfony", "php", "node", "python", "static"] as const;
export type ProjectKind = (typeof PROJECT_KINDS)[number];
/** What the user chose; everything left out is Devluma's pick (see the plan). */
export interface ProjectSetupRequest {
  name: string;
  kind: ProjectKind;
  /** Relative to `www`; follows the name when left out. */
  folder?: string;
  runtimeVersion?: string;
  /** A `ChoiceOption.value`; the database also takes "none". */
  webServer?: string;
  database?: string;
  mail?: boolean;
  domain?: string;
  /** Left out = on where it can work. */
  https?: boolean;
  /** With HTTPS: trust Devluma's local CA too. Only ever the user's own choice. */
  trustCertificate?: boolean;
  /** Install Adminer. */
  databaseManager?: boolean;
  webRoot?: string;
  starterPage?: boolean;
  appVersion?: string;
  laravel?: LaravelOptions;
  nodePackageManagers?: ("pnpm" | "yarn")[];
}
const setupOptionSchema = z.object({
  value: z.string(),
  label: z.string(),
  need: z.enum(["ready", "start", "create", "download"]),
  downloadBytes: z.number().int().nonnegative(),
  port: z.number().int().nullable(),
  problem: z.string().nullable(),
});
export type SetupOption = z.infer<typeof setupOptionSchema>;
const setupChoiceSchema = z.object({
  label: z.string(),
  value: z.string(),
  options: z.array(setupOptionSchema),
  optional: z.boolean(),
});
export type SetupChoice = z.infer<typeof setupChoiceSchema>;
export const projectSetupPlanSchema = z.object({
  kind: z.enum(PROJECT_KINDS),
  folder: z.string(),
  targetPath: z.string(),
  folderState: z.enum(["new", "empty", "has_files"]),
  detected: z.string().nullable(),
  domain: z.string().nullable(),
  url: z.string().nullable(),
  starterPage: z.boolean().nullable(),
  runtime: setupChoiceSchema.nullable(),
  webServer: setupChoiceSchema.nullable(),
  database: setupChoiceSchema.nullable(),
  mail: setupChoiceSchema.nullable(),
  databaseInfo: z
    .object({
      engine: z.string(),
      host: z.string(),
      port: z.number().int().nullable(),
      user: z.string().nullable(),
      name: z.string().nullable(),
    })
    .nullable(),
  /** The site gets HTTPS; null without a site. */
  https: z.boolean().nullable(),
  /** Why HTTPS is off although nobody turned it off. */
  httpsNote: z.string().nullable(),
  certificateTrusted: z.boolean(),
  /** Offered when no database tool is installed yet. */
  databaseManager: setupOptionSchema.nullable(),
  steps: z.array(
    z.object({
      label: z.string(),
      detail: z.string().nullable(),
      downloadBytes: z.number().int().nonnegative(),
    }),
  ),
  downloadBytes: z.number().int().nonnegative(),
  problem: z.object({ field: z.string(), message: z.string() }).nullable(),
});
export type ProjectSetupPlan = z.infer<typeof projectSetupPlanSchema>;
export const unaddedFolderSchema = z.object({
  folder: z.string(),
  label: z.string(),
  /** Null when the files don't tell; the user picks one. */
  kind: z.enum(PROJECT_KINDS).nullable(),
  /** The domain its site would get. */
  domain: z.string().default(""),
  /** Why Devluma can't make a site for it by itself. */
  problem: z.string().nullable().default(null),
});
export type UnaddedFolder = z.infer<typeof unaddedFolderSchema>;

// `services/worktrees.rs` (ADR 0037).
export type WorktreeDatabase = "shared" | "copy" | "fresh";
export interface WorktreeRequest {
  projectId: string;
  branch: string;
  createBranch: boolean;
  /** A worktree made outside Devluma. */
  path: string | null;
  database: WorktreeDatabase;
}
export const worktreePlanSchema = z.object({
  folder: z.string(),
  branch: z.string(),
  domain: z.string().nullable(),
  database: z.string().nullable(),
  newDatabase: z.string().nullable(),
  steps: z.array(z.string()),
  notes: z.array(z.string()),
  problems: z.array(z.string()),
});
export type WorktreePlan = z.infer<typeof worktreePlanSchema>;
export const worktreeViewSchema = z.object({
  path: z.string(),
  branch: z.string().nullable(),
  missing: z.boolean(),
  projectId: z.string().nullable(),
  projectName: z.string().nullable(),
  url: z.string().nullable(),
  managed: z.boolean(),
  ownDatabase: z.string().nullable(),
});
export type WorktreeView = z.infer<typeof worktreeViewSchema>;
export const worktreeOverviewSchema = z.object({
  gitInstalled: z.boolean(),
  repository: z.boolean(),
  parentId: z.string().nullable(),
  parentName: z.string().nullable(),
  worktrees: z.array(worktreeViewSchema),
  branches: z.array(z.string()),
  problem: z.string().nullable(),
});
export type WorktreeOverview = z.infer<typeof worktreeOverviewSchema>;
export const worktreeRemovalSchema = z.object({
  folder: z.string(),
  branch: z.string().nullable(),
  changes: z.number().nullable(),
  detached: z.boolean(),
  database: z.string().nullable(),
  needsConfirmation: z.boolean(),
});
export type WorktreeRemoval = z.infer<typeof worktreeRemovalSchema>;

// `services/node_tools.rs` (pnpm / Yarn through Corepack).
export const NODE_PACKAGE_MANAGERS = ["pnpm", "yarn"] as const;
export type NodePackageManager = (typeof NODE_PACKAGE_MANAGERS)[number];
export const nodeToolsSchema = z.object({
  installationId: z.string(),
  corepack: z.boolean(),
  enabled: z.array(z.enum(NODE_PACKAGE_MANAGERS)),
});
export type NodeTools = z.infer<typeof nodeToolsSchema>;

// `services/composer.rs` `ComposerStatus`.
export const composerStatusSchema = z.object({
  composerVersion: z.string().nullable(),
  phpVersion: z.string().nullable(),
  phpInstallationId: z.string().nullable(),
  missingExtensions: z.array(z.string()),
  hasComposerJson: z.boolean(),
  hasVendor: z.boolean(),
  running: z.boolean(),
});
export type ComposerStatus = z.infer<typeof composerStatusSchema>;

// `commands/services.rs` `PortStatus`.
export const portStatusSchema = z.object({
  port: z.number().int(),
  usedBy: z.string().nullable(),
  assignedTo: z.string().nullable(),
});
export type PortStatus = z.infer<typeof portStatusSchema>;

// `commands/services.rs` / `services/supervisor`.
export const serviceViewSchema = z.object({
  id: z.string(),
  packageInstallationId: z.string(),
  instanceName: z.string(),
  serviceType: z.string(),
  lifecycleAdapter: z.string(),
  desiredState: z.string(),
  observedState: z.enum(SERVICE_STATES),
  port: z.number().int().nullable(),
  bindAddress: z.string().nullable(),
  configPath: z.string().nullable(),
  dataPath: z.string().nullable(),
  pid: z.number().int().nullable(),
  processStartedAt: z.string().nullable(),
  healthStatus: z.string(),
  lastExitCode: z.number().int().nullable(),
  lastErrorCode: z.string().nullable(),
  jobName: z.string().nullable(),
  adminPort: z.number().int().nullable(),
  updatedAt: z.string(),
  role: z.enum(["web_server", "database", "fast_cgi", "mail", "search"]).nullable(),
  packageId: z.string(),
  packageName: z.string(),
  version: z.string(),
  /** For a service that isn't running: its ports another program is already using. */
  portConflicts: z.array(z.object({ port: z.number().int(), usedBy: z.string() })),
});
export type ServiceView = z.infer<typeof serviceViewSchema>;

export const serviceStatusSchema = z.object({
  serviceId: z.string(),
  observedState: z.enum(SERVICE_STATES),
  healthStatus: z.string(),
  pid: z.number().int().nullable(),
  lastExitCode: z.number().int().nullable(),
  lastErrorCode: z.string().nullable(),
});
export type ServiceStatus = z.infer<typeof serviceStatusSchema>;

export const serviceDetailsSchema = z.object({
  serviceDir: z.string(),
  configPath: z.string(),
  configText: z.string().nullable(),
  dataPath: z.string().nullable(),
  logs: z.array(z.object({ label: z.string(), path: z.string(), lines: z.array(z.string()) })),
});
export type ServiceDetails = z.infer<typeof serviceDetailsSchema>;

export interface CreateServiceRequest {
  installationId: string;
  name: string;
  port: number;
  adminPort?: number;
  dataPath?: string;
  useExistingData: boolean;
}

export const operationStartedSchema = z.object({ operationId: z.string() });

// `services/hosts.rs`.
export const hostsPlanSchema = z.object({
  path: z.string(),
  sha256Before: z.string(),
  entries: z.array(z.object({ ip: z.string(), domain: z.string() })),
  changes: z.array(z.object({ domain: z.string(), ipAddress: z.string(), action: z.string() })),
  diff: z.string(),
  needsElevation: z.boolean(),
  unchanged: z.boolean(),
});
export type HostsPlan = z.infer<typeof hostsPlanSchema>;

const hostsLineSchema = z.object({
  line: z.number().int(),
  ip: z.string(),
  hostnames: z.array(z.string()),
  comment: z.string().nullable(),
  managed: z.boolean(),
});
export const hostsViewSchema = z.object({
  path: z.string(),
  needsElevation: z.boolean(),
  /** Devluma's own lines only (tagged `# managed by devluma`). */
  entries: z.array(hostsLineSchema),
  /** Other entries in the file; Devluma never lists or edits them. */
  otherCount: z.number().int().nonnegative(),
  /** Devluma's tag on a non-loopback line: left alone and reported. */
  strayTags: z.array(hostsLineSchema),
  backups: z.array(
    z.object({
      id: z.string(),
      originalPath: z.string(),
      backupPath: z.string(),
      sha256Before: z.string(),
      sha256After: z.string().nullable(),
      reason: z.string(),
      operationId: z.string().nullable(),
      createdAt: z.string(),
      changes: z.array(z.object({ domain: z.string(), ipAddress: z.string(), action: z.string() })),
    }),
  ),
});
export type HostsView = z.infer<typeof hostsViewSchema>;

export interface HostsChangeRequest {
  removeDomains?: string[];
  restoreBackupId?: string;
  expectedSha256?: string;
}

// `services/sites.rs`.
export const sitePlanSchema = z.object({
  octane: z.object({ installationId: z.string(), phpVersion: z.string() }).nullable().default(null),
  siteId: z.string(),
  domain: z.object({ normalized: z.string(), warnings: z.array(z.string()) }),
  url: z.string(),
  documentRoot: z.string(),
  configPath: z.string(),
  configText: z.string(),
  configDiff: z.string(),
  /** The site passes requests to an app on this port of this computer. */
  proxyPort: z.number().int().nullable().default(null),
  /** The Node.js app Devluma will run for the site (ADR 0028). */
  node: z
    .object({
      installationId: z.string(),
      version: z.string(),
      script: z.string(),
      command: z.string(),
    })
    .nullable()
    .default(null),
  php: z
    .object({
      installationId: z.string(),
      version: z.string(),
      port: z.number().int(),
      /** PHP built into the web server (FrankenPHP): no backend, no project pin. */
      embedded: z.boolean(),
    })
    .nullable(),
  https: z
    .object({
      port: z.number().int(),
      url: z.string(),
      certificateId: z.string().nullable(),
      caExists: z.boolean(),
      caTrusted: z.boolean(),
    })
    .nullable(),
  hosts: hostsPlanSchema.nullable(),
  webServerRunning: z.boolean(),
  warnings: z.array(z.string()),
});
export type SitePlan = z.infer<typeof sitePlanSchema>;

// `services/sites.rs`: changing the domain suffix renames the sites under the old one.
const domainRenameSchema = z.object({
  siteId: z.string(),
  projectName: z.string(),
  from: z.string(),
  to: z.string(),
  https: z.boolean(),
  hostsManaged: z.boolean(),
});
export const suffixChangePlanSchema = z.object({
  from: z.string(),
  to: z.string(),
  renames: z.array(domainRenameSchema),
  /** Under the old suffix but can't be renamed; they keep their domain. */
  skipped: z.array(domainRenameSchema.extend({ reason: z.string() })),
  /** Sites that aren't under the old suffix. */
  kept: z.array(z.string()),
  hosts: hostsPlanSchema.nullable(),
});
export type SuffixChangePlan = z.infer<typeof suffixChangePlanSchema>;

export interface DomainSuffixChangeRequest {
  from: string;
  to: string;
  expectedHostsSha256?: string;
}

export const siteViewSchema = z.object({
  id: z.string(),
  projectId: z.string(),
  domain: z.string(),
  documentRoot: z.string(),
  webServerServiceId: z.string(),
  phpInstallationId: z.string().nullable(),
  httpPort: z.number().int(),
  httpsPort: z.number().int().nullable(),
  sslEnabled: z.boolean(),
  configPath: z.string(),
  configHash: z.string().nullable(),
  status: z.string(),
  hostsManaged: z.boolean(),
  /** Extra domains, served like the main one. */
  aliases: z.array(z.string()).default([]),
  /** The site passes requests to an app on this port instead of serving files. */
  proxyPort: z.number().int().nullable().default(null),
  createdAt: z.string(),
  updatedAt: z.string(),
  projectName: z.string(),
  webServerName: z.string(),
  webServerRunning: z.boolean(),
  url: z.string(),
  httpsUrl: z.string().nullable(),
  phpVersion: z.string().nullable(),
  /** PHP built into the web server (FrankenPHP): its version. */
  embeddedPhp: z.string().nullable(),
  phpOutdated: z.boolean(),
  configPresent: z.boolean(),
  /** The Node.js app Devluma runs for this site (ADR 0028). */
  nodeApp: z
    .object({ serviceId: z.string(), script: z.string(), state: z.enum(SERVICE_STATES) })
    .nullable()
    .default(null),
  /** Laravel Octane keeping the app loaded (ADR 0036). */
  octane: z
    .object({ serviceId: z.string(), port: z.number().nullable(), state: z.enum(SERVICE_STATES) })
    .nullable()
    .default(null),
  /** Laravel Reverb for this site's WebSockets (ADR 0035). */
  reverb: z
    .object({ serviceId: z.string(), port: z.number().nullable(), state: z.enum(SERVICE_STATES) })
    .nullable()
    .default(null),
});
export type SiteView = z.infer<typeof siteViewSchema>;

export const siteCheckSchema = z.object({
  url: z.string(),
  status: z.number().int().nullable(),
  message: z.string(),
});
export type SiteCheck = z.infer<typeof siteCheckSchema>;

export interface SiteRequest {
  siteId?: string;
  projectId: string;
  domain: string;
  webServerServiceId: string;
  usePhp: boolean;
  documentRoot?: string;
  manageHosts: boolean;
  expectedHostsSha256?: string;
  https: boolean;
  /** Extra domains; a name without a dot is a subdomain of the main one. */
  aliases: string[];
  /** Pass requests to an app on this port of this computer instead of serving files. */
  proxyPort?: number;
  /** Run this `package.json` script as the site's app; Devluma chooses the port. */
  nodeScript?: string;
  /** Keep the app loaded with Laravel Octane. */
  octane?: boolean;
  /** Run Laravel Reverb for the site. */
  reverb?: boolean;
}

// `services/setup.rs`, `services/storage.rs`.
export const setupStatusSchema = z.object({
  completed: z.boolean(),
  storage: z.object({
    root: z.string(),
    mode: z.enum(["portable", "custom", "profile"]),
    exeDir: z.string().nullable(),
    exeDirWritable: z.boolean(),
  }),
  canChangeStorage: z.boolean(),
  freeBytes: z.number().int().nullable(),
  missingPrerequisite: z.string().nullable(),
  catalogVersion: z.string(),
  catalogProblems: z.number().int(),
  installedPackages: z.number().int(),
});
export type SetupStatus = z.infer<typeof setupStatusSchema>;

// `services/updates.rs`, `commands/updates.rs`.
export const updateSettingsSchema = z.object({
  appUrl: z.string().nullable(),
  catalogUrl: z.string().nullable(),
  currentVersion: z.string(),
  catalogVersion: z.string(),
  pendingCatalogVersion: z.string().nullable(),
});
export type UpdateSettings = z.infer<typeof updateSettingsSchema>;
export const catalogCheckSchema = z.object({
  currentVersion: z.string(),
  availableVersion: z.string().nullable(),
  message: z.string(),
});
export const appUpdateSchema = z.object({
  currentVersion: z.string(),
  availableVersion: z.string().nullable(),
  notes: z.string().nullable(),
  date: z.string().nullable(),
});
export type AppUpdate = z.infer<typeof appUpdateSchema>;

// `services/diagnostics.rs`.
export const diagnosticsPreviewSchema = z.object({
  sections: z.array(z.object({ file: z.string(), title: z.string(), content: z.string() })),
  neverIncluded: z.array(z.string()),
  pathsMasked: z.boolean(),
});
export type DiagnosticsPreview = z.infer<typeof diagnosticsPreviewSchema>;

// `services/uninstall.rs`.
export const uninstallPlanSchema = z.object({
  installationId: z.string(),
  packageId: z.string(),
  version: z.string(),
  installPath: z.string(),
  blockingServices: z.array(z.string()),
  blockingSites: z.array(z.string()),
  pinsCleared: z.array(z.string()),
  clearsGlobalDefault: z.boolean(),
  backendsRemoved: z.number().int(),
  kept: z.array(z.string()),
  canUninstall: z.boolean(),
});
export type UninstallPlan = z.infer<typeof uninstallPlanSchema>;

// `services/versions.rs`.
export const versionOptionSchema = z.object({
  version: z.string(),
  architecture: z.enum(ARCHITECTURES),
  installed: z.boolean(),
  /** Newer than the version being changed. */
  newer: z.boolean(),
  /** This version reads the data folders of services on the current one. */
  keepsData: z.boolean(),
  recommended: z.boolean(),
  sizeBytes: z.number().int(),
});
export type VersionOption = z.infer<typeof versionOptionSchema>;
export const versionPlanSchema = uninstallPlanSchema.extend({
  packageName: z.string(),
  /** Tools: another version always replaces this one. */
  singleVersion: z.boolean(),
  movableServices: z.array(z.string()),
  databaseServices: z.array(z.string()),
  stops: z.array(z.string()),
  notes: z.array(z.string()),
  options: z.array(versionOptionSchema),
});
export type VersionPlan = z.infer<typeof versionPlanSchema>;
// `services/update_all.rs`, `services/supervisor/switch.rs` and `services/health.rs` (ADR 0038).
export const updateSchema = z.object({
  installationId: z.string(),
  packageId: z.string(),
  packageName: z.string(),
  from: z.string(),
  to: z.string(),
  architecture: z.enum(ARCHITECTURES),
  /** Why "Install all" leaves it out. */
  blocked: z.string().nullable(),
});
export type Update = z.infer<typeof updateSchema>;
export const serviceVersionSchema = z.object({
  installationId: z.string(),
  version: z.string(),
  current: z.boolean(),
  sameData: z.boolean(),
  hasData: z.boolean(),
});
export type ServiceVersion = z.infer<typeof serviceVersionSchema>;
export const healthSchema = z.object({
  level: z.enum(["ok", "stopped", "attention", "down"]),
  problems: z.array(z.object({ message: z.string(), page: z.string() })),
});
export type Health = z.infer<typeof healthSchema>;

export interface ChangeVersionRequest {
  installationId: string;
  version: string;
  architecture: Architecture;
  removeOld: boolean;
}

// `services/databases.rs`.
export const databaseServiceSchema = z.object({
  serviceId: z.string(),
  name: z.string(),
  engine: z.enum(["mariadb", "mysql", "postgresql", "mongodb"]),
  version: z.string(),
  observedState: z.string(),
  healthStatus: z.string(),
  dataPath: z.string().nullable(),
  dataInitialized: z.boolean(),
  connection: z
    .object({
      host: z.string(),
      port: z.number().int(),
      user: z.string().nullable(),
      url: z.string(),
      cli: z.string().nullable(),
      credentialNote: z.string(),
    })
    .nullable(),
  logicalBackups: z.boolean(),
});
export type DatabaseServiceView = z.infer<typeof databaseServiceSchema>;

// `services/db_tools.rs` (ADR 0021).
export const dbToolSchema = z.enum(["phpmyadmin", "adminer", "heidisql", "pgadmin"]);
export type DbTool = z.infer<typeof dbToolSchema>;
export const dbToolChoiceSchema = z.object({
  serviceId: z.string(),
  tool: dbToolSchema,
  name: z.string(),
  web: z.boolean(),
  user: z.string(),
  available: z.boolean(),
  reason: z.string().nullable(),
  installPackageId: z.string().nullable(),
  url: z.string().nullable(),
});
export type DbToolChoice = z.infer<typeof dbToolChoiceSchema>;
export const openedToolSchema = z.object({
  tool: dbToolSchema,
  operationId: z.string(),
  url: z.string().nullable(),
  note: z.string().nullable(),
});
export type OpenedTool = z.infer<typeof openedToolSchema>;
export const backupRecordSchema = z.object({
  id: z.string(),
  serviceInstanceId: z.string().nullable(),
  serviceName: z.string(),
  engine: z.string(),
  kind: z.enum(["logical", "snapshot"]),
  databaseName: z.string().nullable(),
  path: z.string(),
  sizeBytes: z.number().int(),
  sha256: z.string().nullable(),
  note: z.string().nullable(),
  operationId: z.string().nullable(),
  createdAt: z.string(),
});
export type BackupRecord = z.infer<typeof backupRecordSchema>;
export const restorePlanSchema = z.object({
  backup: backupRecordSchema,
  serviceId: z.string(),
  serviceName: z.string(),
  targetDatabase: z.string().nullable(),
  overwrites: z.boolean(),
  effects: z.array(z.string()),
  blocked: z.string().nullable(),
});
export type RestorePlan = z.infer<typeof restorePlanSchema>;
// `services/project_backups.rs` (ADR 0022): project restore points.
export const restorePointSchema = z.object({
  id: z.string(),
  projectId: z.string(),
  projectName: z.string(),
  name: z.string(),
  path: z.string(),
  fileCount: z.number().int(),
  sizeBytes: z.number().int(),
  /** node_modules and vendor were left out (the current ones are kept on restore). */
  skippedDependencies: z.boolean(),
  operationId: z.string().nullable(),
  createdAt: z.string(),
  databases: z.array(backupRecordSchema),
  filesPresent: z.boolean(),
});
export type RestorePoint = z.infer<typeof restorePointSchema>;
export const restorePointDatabaseOptionSchema = z.object({
  serviceId: z.string(),
  serviceName: z.string(),
  engine: z.enum(["mariadb", "mysql", "postgresql", "mongodb"]),
  running: z.boolean(),
  usedByProject: z.boolean(),
  databases: z.array(z.string()),
  unavailable: z.string().nullable(),
});
export type RestorePointDatabaseOption = z.infer<typeof restorePointDatabaseOptionSchema>;
export const restorePointPreviewSchema = z.object({
  restorePoint: restorePointSchema.omit({ filesPresent: true }),
  projectFolder: z.string(),
  effects: z.array(z.string()),
  blocked: z.string().nullable(),
});
export type RestorePointPreview = z.infer<typeof restorePointPreviewSchema>;
export interface CreateRestorePointRequest {
  projectId: string;
  name: string;
  databases: { serviceId: string; database: string }[];
  skipDependencies: boolean;
}

export interface RestoreRequest {
  backupId: string;
  serviceId?: string;
  targetDatabase?: string;
  confirmOverwrite: boolean;
}

// `services/tunnels.rs`.
export const ngrokStatusSchema = z.object({
  path: z.string().nullable(),
  version: z.string().nullable(),
  problem: z.string().nullable(),
  tokenSaved: z.boolean(),
  detected: z.array(z.string()),
});
export type NgrokStatus = z.infer<typeof ngrokStatusSchema>;

// `services::frankenphp` (ADR 0019): the user's own frankenphp.exe.
export const frankenphpStatusSchema = z.object({
  path: z.string().nullable(),
  /** Downloaded by Devluma with a verified build attestation (else the user's own exe). */
  verifiedDownload: z.boolean(),
  version: z.string().nullable(),
  phpVersion: z.string().nullable(),
  installationId: z.string().nullable(),
  problem: z.string().nullable(),
  services: z.array(z.string()),
  detected: z.array(z.string()),
});
export type FrankenphpStatus = z.infer<typeof frankenphpStatusSchema>;

// `services/php_extensions.rs` `PhpExtensionView`.
export const phpExtensionSchema = z.object({
  id: z.string(),
  displayName: z.string(),
  description: z.string(),
  version: z.string(),
  license: z.string(),
  homepageUrl: z.string(),
  /** Installed without turning it on in php.ini (Xdebug). */
  onRequest: z.boolean(),
  /** `null`: no official build for this PHP line. */
  sizeBytes: z.number().nullable(),
  sourceHost: z.string().nullable(),
  installed: z.boolean(),
  /** `null` when Devluma didn't install it. */
  installedVersion: z.string().nullable(),
  enabled: z.boolean(),
  updateAvailable: z.boolean(),
});
export type PhpExtension = z.infer<typeof phpExtensionSchema>;

// `services/php_extensions.rs` `ProjectRequirements`.
export const extensionRequirementSchema = z.object({
  extension: z.string(),
  neededBy: z.array(z.string()),
  state: z.enum(["loaded", "off", "installable", "unavailable"]),
});
export type ExtensionRequirement = z.infer<typeof extensionRequirementSchema>;
export const projectExtensionsSchema = z.object({
  phpVersion: z.string().nullable(),
  phpInstallationId: z.string().nullable(),
  requirements: z.array(extensionRequirementSchema),
});

// `services/capture.rs`.
export const captureEntrySchema = z.object({
  id: z.number(),
  run: z.object({ id: z.string(), kind: z.string(), label: z.string() }),
  kind: z.enum(["dump", "query", "log", "view", "job", "request"]),
  /** Unix time in seconds. */
  at: z.number(),
  text: z.string(),
  title: z.string(),
  details: z.string(),
  file: z.string().nullable(),
  line: z.number().nullable(),
  ms: z.number().nullable(),
});
export type CaptureEntry = z.infer<typeof captureEntrySchema>;
export const captureStatusSchema = z.object({
  on: z.boolean(),
  phpVersions: z.array(z.string()),
  entries: z.array(captureEntrySchema),
  /** Entries up to this id are gone. */
  goneUntil: z.number(),
});
export type CaptureStatus = z.infer<typeof captureStatusSchema>;

// `services/mail.rs`.
export const mailSummarySchema = z.object({
  id: z.string(),
  from: z.string(),
  to: z.array(z.string()),
  subject: z.string(),
  snippet: z.string(),
  receivedAt: z.string(),
  read: z.boolean(),
  attachments: z.number(),
  /** SMTP user name the app signed in with. */
  inbox: z.string().nullable(),
});
export type MailSummary = z.infer<typeof mailSummarySchema>;
export const mailListSchema = z.object({ total: z.number(), messages: z.array(mailSummarySchema) });
export const mailMessageSchema = z.object({
  html: z.string(),
  text: z.string(),
  raw: z.string(),
  attachments: z.array(
    z.object({
      partId: z.string(),
      fileName: z.string(),
      contentType: z.string(),
      sizeBytes: z.number(),
    }),
  ),
});
export type MailMessage = z.infer<typeof mailMessageSchema>;

// `services/laravel_log.rs` `LaravelLog`.
export const laravelLogEntrySchema = z.object({
  time: z.string(),
  environment: z.string(),
  level: z.string(),
  message: z.string(),
  details: z.string(),
});
export type LaravelLogEntry = z.infer<typeof laravelLogEntrySchema>;
export const laravelLogSchema = z.object({
  file: z.string().nullable(),
  path: z.string().nullable(),
  sizeBytes: z.number(),
  truncated: z.boolean(),
  entries: z.array(laravelLogEntrySchema),
});

// `services/debugging.rs` `PhpDebugging`.
export const phpDebuggingSchema = z.object({
  /** Xdebug is installed for this PHP version. */
  available: z.boolean(),
  enabled: z.boolean(),
  editorPort: z.number(),
  sites: z.array(z.string()),
  editorListening: z.boolean(),
});
export type PhpDebuggingStatus = z.infer<typeof phpDebuggingSchema>;

// `services/laravel_cli.rs` `LaravelCliStatus`.
export const laravelCliStatusSchema = z.object({
  /** The version `laravel` runs in Devluma's terminals. */
  current: z.object({ installationId: z.string(), version: z.string(), installPath: z.string() }).nullable(),
  latest: z
    .object({ version: z.string(), published: z.string().nullable(), releaseUrl: z.string() })
    .nullable(),
  updateAvailable: z.boolean(),
  /** The latest release is installed but terminals use another version. */
  latestInstalled: z.boolean(),
  checkedAt: z.string().nullable(),
  checkError: z.string().nullable(),
});
export type LaravelCliStatus = z.infer<typeof laravelCliStatusSchema>;
export const laravelCliReleaseSchema = z.object({
  version: z.string(),
  published: z.string().nullable(),
  installed: z.boolean(),
});
export type LaravelCliRelease = z.infer<typeof laravelCliReleaseSchema>;
export const shareProviderSchema = z.enum(["cloudflare", "ngrok"]);
export type ShareProvider = z.infer<typeof shareProviderSchema>;
export interface ShareOptions {
  provider: ShareProvider;
  /** E-mail addresses or `*@domain` (Cloudflare only); empty lets anyone in. */
  allowed: string[];
  showErrors: boolean;
}
export const shareInfoSchema = z.object({
  /** The installed cloudflared version. */
  cloudflared: z.string().nullable(),
  ngrokReady: z.boolean(),
  notes: z.array(z.string()),
});
export type ShareInfo = z.infer<typeof shareInfoSchema>;
export const tunnelViewSchema = z.object({
  siteId: z.string(),
  domain: z.string(),
  provider: shareProviderSchema,
  allowed: z.array(z.string()),
  showErrors: z.boolean(),
  endsAt: z.string(),
  publicUrl: z.string().nullable(),
  running: z.boolean(),
  startedAt: z.string(),
  lastError: z.string().nullable(),
});
export type TunnelView = z.infer<typeof tunnelViewSchema>;

// `services/certificates.rs` `CertificateView`.
export const certificateSchema = z.object({
  id: z.string(),
  commonName: z.string(),
  sans: z.array(z.string()),
  certificatePath: z.string(),
  privateKeyPath: z.string(),
  issuerType: z.enum(["local_ca", "local_ca_signed"]),
  fingerprintSha256: z.string(),
  notBefore: z.string(),
  notAfter: z.string(),
  trustStore: z.string().nullable(),
  trusted: z.boolean(),
  createdAt: z.string(),
  updatedAt: z.string(),
});
export const certificateViewSchema = certificateSchema.extend({
  daysLeft: z.number().int(),
  expiringSoon: z.boolean(),
  expired: z.boolean(),
  trustedNow: z.boolean(),
  boundSites: z.array(z.string()),
  keyProtection: z.string(),
});
export type CertificateView = z.infer<typeof certificateViewSchema>;

// Settings (ADR 0015) — mirrors `services::preferences` and `commands::settings`.
export const terminalProgramSchema = z.enum(["power_shell", "command_prompt", "cmder"]);
export type TerminalProgram = z.infer<typeof terminalProgramSchema>;
export const defaultPortsSchema = z.object({
  nginx: z.number(),
  apache: z.number(),
  caddy: z.number(),
  caddyAdmin: z.number(),
  mariadb: z.number(),
  mysql: z.number(),
  postgresql: z.number(),
  mongodb: z.number(),
  mailpit: z.number(),
  mailpitWeb: z.number(),
  meilisearch: z.number(),
});
export type DefaultPorts = z.infer<typeof defaultPortsSchema>;
export const preferencesSchema = z.object({
  domainSuffix: z.string(),
  httpsPort: z.number().nullable(),
  terminal: terminalProgramSchema,
  defaultPorts: defaultPortsSchema,
  startServices: z.array(z.string()),
  downloadTimeouts: z.object({ connectSecs: z.number(), idleSecs: z.number() }),
  /** What the window's close button does (`services::preferences::CloseAction`). */
  closeAction: z.enum(["ask", "tray", "quit"]),
  /** AI tools may use Devluma's MCP server. */
  mcpEnabled: z.boolean(),
});
export type Preferences = z.infer<typeof preferencesSchema>;
export type CloseAction = Preferences["closeAction"];
export const launchAtLoginSchema = z.enum(["off", "on", "other_copy"]);
export type LaunchAtLogin = z.infer<typeof launchAtLoginSchema>;
export const preferencesViewSchema = z.object({
  preferences: preferencesSchema,
  suggestedSuffixes: z.array(z.string()),
  suffixAdvice: z.object({ httpsSupported: z.boolean(), warnings: z.array(z.string()) }),
  cmderInstalled: z.boolean(),
  launchAtLogin: launchAtLoginSchema,
  launchAtLoginSupported: z.boolean(),
});
export type PreferencesView = z.infer<typeof preferencesViewSchema>;
export const terminalOpenedSchema = z.object({
  program: terminalProgramSchema,
  pathPrefix: z.array(z.string()),
});
export const storageUsageSchema = z.object({
  root: z.string(),
  folders: z.array(z.object({ key: z.string(), path: z.string(), bytes: z.number(), files: z.number() })),
});
export type StorageUsage = z.infer<typeof storageUsageSchema>;

// Scheduled jobs (ADR 0017) — mirrors `services::scheduler` and `persistence::scheduler`.
export const JOB_KINDS = ["artisan_schedule", "php_script", "command"] as const;
export const jobKindSchema = z.enum(JOB_KINDS);
export type JobKind = z.infer<typeof jobKindSchema>;
export const JOB_STATUSES = ["active", "executing", "muted", "failed"] as const;
export type JobStatus = (typeof JOB_STATUSES)[number];
export const RUN_STATUSES = ["running", "succeeded", "failed", "timed_out", "skipped", "stopped"] as const;
export type RunStatus = (typeof RUN_STATUSES)[number];

export const jobRunSchema = z.object({
  id: z.string(),
  jobId: z.string(),
  trigger: z.string(),
  status: z.enum(RUN_STATUSES),
  exitCode: z.number().int().nullable(),
  message: z.string().nullable(),
  startedAt: z.string(),
  finishedAt: z.string().nullable(),
});
export type JobRun = z.infer<typeof jobRunSchema>;

export const commandPreviewSchema = z.object({
  executable: z.string(),
  args: z.array(z.string()),
  workingDir: z.string(),
  pathPrefix: z.array(z.string()),
});
export type CommandPreview = z.infer<typeof commandPreviewSchema>;

export const jobViewSchema = z.object({
  id: z.string(),
  projectId: z.string(),
  projectName: z.string(),
  name: z.string(),
  kind: jobKindSchema,
  program: z.string().nullable(),
  args: z.array(z.string()),
  cron: z.string(),
  scheduleText: z.string(),
  enabled: z.boolean(),
  timeoutSecs: z.number().int(),
  status: z.enum(JOB_STATUSES),
  nextRun: z.string().nullable(),
  lastRun: jobRunSchema.nullable(),
  runningSince: z.string().nullable(),
  command: commandPreviewSchema.nullable(),
  problem: z.string().nullable(),
});
export type JobView = z.infer<typeof jobViewSchema>;

export const jobPreviewSchema = z.object({
  command: commandPreviewSchema,
  cron: z.string(),
  scheduleText: z.string(),
  nextRuns: z.array(z.string()),
});
export type JobPreview = z.infer<typeof jobPreviewSchema>;

export interface JobRequest {
  id?: string;
  projectId: string;
  name: string;
  kind: JobKind;
  program?: string;
  args: string[];
  cron: string;
  timeoutSecs: number;
  enabled: boolean;
}

export const jobEventSchema = z.object({ jobId: z.string() });
