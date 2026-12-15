import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const appSource = readFileSync(new URL("./App.tsx", import.meta.url), "utf8");
const settingsSource = readFileSync(new URL("./settings.ts", import.meta.url), "utf8");
const projectsViewSource = readFileSync(new URL("./ProjectsView.tsx", import.meta.url), "utf8");
const projectsCss = readFileSync(new URL("./projects-view.css", import.meta.url), "utf8");
const rustSettings = readFileSync(
  new URL("../src-tauri/src/settings.rs", import.meta.url),
  "utf8",
);

describe("projects mode wiring in App", () => {
  it("offers Проекты beside Список and Плитки", () => {
    expect(appSource).toContain('cardLayout === "list" ? "is-active" : ""');
    expect(appSource).toContain('cardLayout === "tiles" ? "is-active" : ""');
    expect(appSource).toContain('cardLayout === "projects" ? "is-active" : ""');
    expect(appSource).toContain("card_layout: \"projects\"");
    expect(appSource).toMatch(/card_layout: "tiles" \}\)\}/);
    expect(appSource).toContain("Проекты");
  });

  it("keeps the list and tiles branches intact and adds projects as a third branch", () => {
    expect(appSource).toContain("projectGroups.map((group) => (");
    expect(appSource).toContain("<ProjectGroup");
    expect(appSource).toContain("filteredAgents.map((agent) => (");
    expect(appSource).toContain("<AgentCard");
    expect(appSource).toContain('cardLayout === "list"');
    expect(appSource).toContain("<ProjectsView");
  });

  it("feeds ProjectsView the filtered population, shared handlers and the app clock", () => {
    const view = appSource.match(/<ProjectsView[\s\S]*?\/>/)?.[0] ?? "";

    expect(view).toContain("agents={filteredAgents}");
    expect(view).toContain("onOpen={openAgent}");
    expect(view).toContain("onAcknowledge={acknowledge}");
    expect(view).toContain("onPickup={pickupReturn}");
    expect(view).toContain("nowMillis={clockNow}");
    expect(view).toContain("density={density}");
  });

  it("keeps ProjectsView inside the shared scroll region", () => {
    expect(appSource).toContain("ref={agentListRef}");
    expect(appSource).toContain("agent-list--${cardLayout}");
    expect(appSource.indexOf("<ProjectsView"))
      .toBeGreaterThan(appSource.indexOf("agent-list--${cardLayout}"));
  });
});

describe("card layout contract", () => {
  it("adds projects to the TypeScript CardLayout without moving the list default", () => {
    expect(settingsSource).toContain('export type CardLayout = "list" | "tiles" | "projects";');
    expect(settingsSource).toContain('card_layout: "list"');
    expect(settingsSource).toContain("schema_version: 1");
  });

  it("adds Projects to the Rust serde CardLayout with snake_case names", () => {
    expect(rustSettings).toMatch(/pub enum CardLayout \{\s*List,\s*Tiles,\s*Projects,\s*\}/);
    expect(rustSettings.match(/#\[serde\(rename_all = "snake_case"\)\]\s*pub enum CardLayout/g))
      .toHaveLength(1);
  });

  it("keeps the Rust default on list schema1 and covers serde roundtrips", () => {
    expect(rustSettings).toContain("card_layout: CardLayout::List,");
    expect(rustSettings).toContain("const SETTINGS_SCHEMA_VERSION: u32 = 1;");
    expect(rustSettings).toContain("fn card_layout_roundtrips_list_tiles_and_projects()");
    expect(rustSettings).toContain("fn default_layout_and_schema_version_remain_list_and_one()");
    expect(rustSettings).toContain("fn stored_list_tiles_and_projects_preferences_all_load()");
    expect(rustSettings).toContain("fn unknown_card_layout_still_falls_back_to_defaults()");
  });
});

describe("ProjectsView component contract", () => {
  it("labels bulk acknowledgement with its actual effect", () => {
    expect(projectsViewSource).toContain("Отметить прочитанными");
    expect(projectsViewSource).toContain("for (const agent of unreadAgents) onAcknowledge(agent)");
  });
  it("renders existing AgentCard with the original three actions", () => {
    expect(projectsViewSource).toContain("<AgentCard");
    expect(projectsViewSource).toContain("onAcknowledge={onAcknowledge}");
    expect(projectsViewSource).toContain("onOpen={onOpen}");
    expect(projectsViewSource).toContain("onPickup={onPickup}");
    expect(projectsViewSource).toContain("nowMillis={nowMillis}");
  });

  it("keeps section disclosure in the component and the explicit plan fallback", () => {
    expect(projectsViewSource).toContain("useState<ReadonlySet<string>>");
    expect(projectsViewSource).toContain("План проекта пока не подключён");
    expect(projectsViewSource).toContain("aria-expanded");
    expect(projectsViewSource).not.toContain("LIST_DISCLOSURE_STORAGE_KEY");
    expect(projectsViewSource).not.toContain("localStorage");
  });

  it("never invents project progress, acceptance or stalled state", () => {
    expect(projectsViewSource).not.toMatch(/percent|%}|progress\.total/);
    expect(projectsViewSource).not.toMatch(/завис|остановлен на этапе|этап принят/);
  });

  it("scopes the new styles to the projects mode", () => {
    expect(projectsViewSource).toContain('import "./projects-view.css"');
    expect(projectsCss).toContain(".agent-list--projects");
    expect(projectsCss).toMatch(/^\.projects-view \{/m);
    expect(projectsCss).not.toMatch(/^\.agent \{/m);
    expect(projectsCss).not.toMatch(/^\.agent-list \{/m);
    expect(projectsCss).not.toMatch(/^\.project-group \{/m);
    expect(projectsCss).not.toMatch(/^\.summary \{/m);
  });
});
