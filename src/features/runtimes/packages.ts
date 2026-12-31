import type { PackageView } from "../../types/dto";

/** `services/install.rs` `OPERATION_TYPE`. */
export const INSTALL_OPERATION = "install_package";

/** `services/versions.rs`: an upgrade or downgrade of an installed version. */
export const CHANGE_VERSION_OPERATION = "change_version";

const VERSION_OPERATIONS = new Set([INSTALL_OPERATION, CHANGE_VERSION_OPERATION, "uninstall_package"]);

/** Operations after which the list of installed versions is out of date. */
export function changesVersions(op: { operationType: string }): boolean {
  return VERSION_OPERATIONS.has(op.operationType);
}

/** "8.4.27-1" vs "8.4.9": positive when `a` is newer (`version_key` in `services/composer.rs`). */
export function compareVersions(a: string, b: string): number {
  const parts = (v: string) => v.split(/[.-]/).map((p) => Number.parseInt(p, 10) || 0);
  const [x, y] = [parts(a), parts(b)];
  for (let i = 0; i < Math.max(x.length, y.length); i++) {
    const d = (x[i] ?? -1) - (y[i] ?? -1);
    if (d !== 0) return d;
  }
  return 0;
}

/** `services/update_all.rs`: every available update, one after another. */
export const UPDATES_OPERATION = "install_updates";

export function installedVersions(p: PackageView): string[] {
  return p.versions.filter((v) => v.installation?.status === "installed").map((v) => v.version);
}
