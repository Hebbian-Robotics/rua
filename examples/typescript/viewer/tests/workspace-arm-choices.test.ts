import { describe, expect, test } from "vitest";
import { groupArmChoices } from "../src/features/control/workspace-arm-choices.js";

describe("the viewer's arm choices", () => {
  test("groups connected arms by workspace without adding offline arms", () => {
    const inventory: NonNullable<Parameters<typeof groupArmChoices>[1]> = {
      workspaces: [
        { role: "admin", workspace: { id: "default", name: "Default" } },
        { role: "admin", workspace: { id: "lab", name: "Lab" } },
        { role: "admin", workspace: { id: "empty", name: "Empty" } },
      ],
      assignments: [
        { id: "left", name: "left", workspace_id: "lab" },
        { id: "right", name: "right", workspace_id: "default" },
        { id: "offline", name: "offline", workspace_id: "empty" },
      ],
    };
    expect(groupArmChoices(["left", "right", "unassigned"], inventory)).toEqual(
      [
        { id: "default", label: "Default", arms: ["right"] },
        { id: "lab", label: "Lab", arms: ["left"] },
        { id: "", label: "Other arms", arms: ["unassigned"] },
      ],
    );
  });

  test("preserves all arm choices when workspace discovery is unavailable", () => {
    expect(groupArmChoices(["left", "right"], undefined)).toEqual([
      { id: "", label: "Arms", arms: ["left", "right"] },
    ]);
  });
});
