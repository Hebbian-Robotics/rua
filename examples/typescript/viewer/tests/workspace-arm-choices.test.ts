import { describe, expect, test } from "vitest";
import { groupArmChoices } from "../src/features/control/workspace-arm-choices.js";

describe("the viewer's arm choices", () => {
  test("groups connected arms by workspace without adding offline arms", () => {
    const inventory = {
      workspaces: [
        { workspace: { id: "default", name: "Default" } },
        { workspace: { id: "lab", name: "Lab" } },
        { workspace: { id: "empty", name: "Empty" } },
      ],
      assignments: [
        { id: "left", workspace_id: "lab" },
        { id: "right", workspace_id: "default" },
        { id: "offline", workspace_id: "empty" },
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
