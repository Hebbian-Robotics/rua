import { robotToolInputUnits } from "./generated/robot-tools.js";

export type LengthUnit = "m" | "mm";
export type AngleUnit = "rad" | "deg";

export function modelUnitsPerServerUnit(
  field: (typeof robotToolInputUnits)[number]["model_field"],
): number {
  const unit = robotToolInputUnits.find((entry) => entry.model_field === field);
  if (unit === undefined) throw new Error(`Missing motion unit for ${field}`);
  return unit.model_units_per_server_unit;
}

const millimetresPerMetre = modelUnitsPerServerUnit("position_mm");
const degreesPerRadian = modelUnitsPerServerUnit("jaw_yaw_degrees");

/** Convert a world position to the metres expected by server motion commands. */
export function positionMetres(
  position: readonly [number, number, number],
  unit: LengthUnit,
): [number, number, number] {
  const [x, y, z] = position;
  switch (unit) {
    case "m":
      return [x, y, z];
    case "mm":
      return [
        x / millimetresPerMetre,
        y / millimetresPerMetre,
        z / millimetresPerMetre,
      ];
  }
  throw new RangeError(`Invalid length unit: ${unit satisfies never}`);
}

/** Convert an angle or angular rate to radians, retaining its time denominator. */
export function angularRadians(value: number, unit: AngleUnit): number {
  switch (unit) {
    case "rad":
      return value;
    case "deg":
      return value / degreesPerRadian;
  }
  throw new RangeError(`Invalid angle unit: ${unit satisfies never}`);
}

/** Convert an angle or angular rate to degrees, retaining its time denominator. */
export function angularDegrees(value: number, unit: AngleUnit): number {
  switch (unit) {
    case "rad":
      return value * degreesPerRadian;
    case "deg":
      return value;
  }
  throw new RangeError(`Invalid angle unit: ${unit satisfies never}`);
}

/** Convert a joint target to radians in the supplied joint order. */
export function jointRadians(
  joints: readonly number[],
  unit: AngleUnit,
): number[] {
  return joints.map((angle) => angularRadians(angle, unit));
}
