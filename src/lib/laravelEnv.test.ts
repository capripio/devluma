import { describe, expect, it } from "vitest";
import type { DatabaseServiceView } from "../types/dto";
import { databaseEnv, mailEnv } from "./laravelEnv";

const view = (engine: DatabaseServiceView["engine"], port: number, user: string | null) =>
  ({
    engine,
    connection: { host: "127.0.0.1", port, user, url: "", cli: null, credentialNote: "" },
  }) as DatabaseServiceView;

describe("Laravel .env lines", () => {
  it("use the server's own port, user and driver", () => {
    expect(databaseEnv(view("mariadb", 3307, "root"), "shop")).toBe(
      "DB_CONNECTION=mariadb\nDB_HOST=127.0.0.1\nDB_PORT=3307\nDB_DATABASE=shop\nDB_USERNAME=root\nDB_PASSWORD=",
    );
    expect(databaseEnv(view("mysql", 3307, "root"), "shop")).toContain("DB_CONNECTION=mysql\n");
    expect(databaseEnv(view("postgresql", 5432, "postgres"), "shop")).toContain("DB_CONNECTION=pgsql\n");
    expect(databaseEnv(view("mongodb", 27017, null), "shop")).toBe(
      "DB_CONNECTION=mongodb\nMONGODB_URI=mongodb://127.0.0.1:27017\nMONGODB_DATABASE=shop",
    );
    expect(mailEnv(1026)).toContain("MAIL_PORT=1026");
  });

  it("aren't offered without connection details", () => {
    expect(databaseEnv({ ...view("mariadb", 1, null), connection: null }, "x")).toBeNull();
  });
});
