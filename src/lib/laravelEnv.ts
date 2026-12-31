import type { DatabaseServiceView } from "../types/dto";

/** Laravel `.env` lines that connect an app to a Devluma database server. */
export function databaseEnv(db: DatabaseServiceView, database: string): string | null {
  const c = db.connection;
  if (!c) return null;
  if (db.engine === "mongodb") {
    return [
      "DB_CONNECTION=mongodb",
      `MONGODB_URI=mongodb://${c.host}:${c.port}`,
      `MONGODB_DATABASE=${database}`,
    ].join("\n");
  }
  const driver = db.engine === "postgresql" ? "pgsql" : db.engine;
  return [
    `DB_CONNECTION=${driver}`,
    `DB_HOST=${c.host}`,
    `DB_PORT=${c.port}`,
    `DB_DATABASE=${database}`,
    `DB_USERNAME=${c.user ?? ""}`,
    "DB_PASSWORD=",
  ].join("\n");
}

/**
 * Laravel `.env` lines for Reverb: the app talks to it directly, browsers through the site.
 * The app's id, key and secret come from `install:broadcasting`.
 */
export function reverbEnv(port: number, siteUrl: string): string {
  const url = new URL(siteUrl);
  const https = url.protocol === "https:";
  return [
    "BROADCAST_CONNECTION=reverb",
    "REVERB_HOST=127.0.0.1",
    `REVERB_PORT=${port}`,
    "REVERB_SCHEME=http",
    `VITE_REVERB_HOST=${url.hostname}`,
    `VITE_REVERB_PORT=${url.port || (https ? 443 : 80)}`,
    `VITE_REVERB_SCHEME=${https ? "https" : "http"}`,
  ].join("\n");
}

/** Laravel `.env` lines for Scout with a local Meilisearch. */
export function searchEnv(port: number): string {
  return ["SCOUT_DRIVER=meilisearch", `MEILISEARCH_HOST=http://127.0.0.1:${port}`].join("\n");
}

/** Laravel `.env` lines that send an app's mail to a local mail catcher. */
export function mailEnv(smtpPort: number): string {
  return [
    "MAIL_MAILER=smtp",
    "MAIL_HOST=127.0.0.1",
    `MAIL_PORT=${smtpPort}`,
    "MAIL_USERNAME=null",
    "MAIL_PASSWORD=null",
  ].join("\n");
}
