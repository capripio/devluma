import { describe, expect, it } from "vitest";
import type { ServiceView } from "../../types/dto";
import { choosableServices, defaultServiceIds } from "./ProjectServices";

const svc = (id: string, serviceType: string, role: ServiceView["role"], port: number) =>
  ({ id, serviceType, role, port, adminPort: null }) as unknown as ServiceView;

describe("project services", () => {
  it("never offers PHP backends or database tools", () => {
    const all = [
      svc("web", "web_server", "web_server", 80),
      svc("db", "database", "database", 3306),
      svc("php", "fastcgi", "fast_cgi", 9000),
      svc("pma", "db_tool", null, 8100),
    ];
    expect(choosableServices(all).map((s) => s.id)).toEqual(["web", "db"]);
    expect(defaultServiceIds(all)).toEqual(["web", "db"]);
  });
});
