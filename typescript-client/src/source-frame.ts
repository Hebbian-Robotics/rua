import type {
  ControlGroupStateSchemaType,
  RobotStateSchemaType,
} from "./generated/api-schemas.js";

/** Each frame's readings for the requested control groups, keyed by source frame ID. */
export type SourceFrameReadings = ReadonlyMap<
  string,
  ReadonlyMap<string, ControlGroupStateSchemaType>
>;

const NO_READINGS: SourceFrameReadings = new Map();

/**
 * Group the requested control groups' readings by the shared source frame they came from.
 *
 * WHY: An empty result for a missing group or a group without a frame keeps a partial
 * update from naming a scene it cannot identify.
 */
export function sourceFrameReadings(
  state: RobotStateSchemaType,
  controlGroups: readonly string[],
): SourceFrameReadings {
  const readings = new Map<string, Map<string, ControlGroupStateSchemaType>>();
  for (const name of controlGroups) {
    const group = state.control_groups.find(
      (sample) => sample.control_group === name,
    );
    const frame = group?.source_frame_id;
    if (group === undefined || frame == null) return NO_READINGS;
    const frameReadings =
      readings.get(frame) ?? new Map<string, ControlGroupStateSchemaType>();
    frameReadings.set(name, group);
    readings.set(frame, frameReadings);
  }
  return readings;
}

/**
 * Readings that belong to one source frame, in argument order, or null until every
 * requested group has reported for the same frame.
 *
 * Groups update independently, so a frame's readings can arrive across two consecutive
 * updates; readings are only ever combined when they share a source frame ID, which is
 * the identity of the scene. A reading from `previous` never matches, so callers can
 * wait for the next scene.
 */
export function sharedFrameReadings(
  prior: SourceFrameReadings,
  current: SourceFrameReadings,
  controlGroups: readonly string[],
  previous: string | null | undefined,
): ControlGroupStateSchemaType[] | null {
  for (const [frame, readings] of current) {
    if (frame === previous) continue;
    const merged = new Map([...(prior.get(frame) ?? []), ...readings]);
    if (merged.size !== controlGroups.length) continue;
    return controlGroups.map((name) => {
      const group = merged.get(name);
      if (group === undefined)
        throw new Error(`No ${name} reading for source frame ${frame}`);
      return group;
    });
  }
  return null;
}
