import { useQuery } from "@tanstack/react-query";
import {
  type WorkspaceArmAssignmentsSchemaType,
  type WorkspaceMembershipsSchemaType,
  workspaceArmAssignmentsSchema,
  workspaceMembershipsSchema,
} from "hebbian-rua";
import { serverJson } from "../../api.js";

interface ArmWorkspaceInventory {
  workspaces: WorkspaceMembershipsSchemaType["workspaces"];
  assignments: WorkspaceArmAssignmentsSchemaType["arms"];
}

interface ArmGroup {
  id: string;
  label: string;
  arms: string[];
}

export function groupArmChoices(
  availableArms: string[],
  inventory: ArmWorkspaceInventory | undefined,
): ArmGroup[] {
  const groups = new Map(
    inventory?.workspaces.map(({ workspace }) => [
      workspace.id,
      { id: workspace.id, label: workspace.name, arms: [] } satisfies ArmGroup,
    ]),
  );
  const assignments = new Map(
    inventory?.assignments.map(({ id, workspace_id }) => [id, workspace_id]),
  );
  const other: ArmGroup = {
    id: "",
    label: groups.size ? "Other arms" : "Arms",
    arms: [],
  };
  for (const arm of availableArms) {
    const workspaceId = assignments.get(arm);
    const group: ArmGroup = (workspaceId && groups.get(workspaceId)) || other;
    group.arms.push(arm);
  }
  return [...groups.values(), other].filter(({ arms }) => arms.length > 0);
}

export function useArmWorkspaceInventory(enabled: boolean) {
  return useQuery({
    queryKey: ["arm-workspaces"],
    enabled,
    retry: false,
    queryFn: async ({ signal }): Promise<ArmWorkspaceInventory> => {
      const [workspaces, assignments] = await Promise.all([
        serverJson("/api/workspaces", { signal }),
        serverJson("/api/arm-assignments", { signal }),
      ]);
      return {
        workspaces: workspaceMembershipsSchema.parse(workspaces).workspaces,
        assignments: workspaceArmAssignmentsSchema.parse(assignments).arms,
      };
    },
  });
}
