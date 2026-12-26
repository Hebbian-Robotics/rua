from pathlib import Path
from typing import Annotated, Literal, Self

from pydantic import BaseModel, ConfigDict, Field, TypeAdapter, model_validator

from hebbian_rua.client.contract.server_api import BasePose
from hebbian_rua.client.contract.wire_types import FiniteFloat

ControlGroupName = Annotated[str, Field(pattern=r"^[A-Za-z0-9_-]+$")]
CONTROL_GROUP_NAMES = TypeAdapter(list[ControlGroupName])


class SimulationModel(BaseModel):
    # CONSTRAINT: The standalone fixture's pinned SDK predates the EffortUnit enum.
    effort_unit: Literal["newton_metres", "percent_of_rated_load"]
    initial_joint_positions_radians: list[FiniteFloat] | None
    gripper_force_fraction: Annotated[FiniteFloat, Field(gt=0, le=1)] | None

    @property
    def reports_load_percent(self) -> bool:
        return self.effort_unit == "percent_of_rated_load"

    def effort_per_newton_metre(self, rated_actuator_force: float) -> float:
        return 100 / rated_actuator_force if self.reports_load_percent else 1.0


class RobotSetupDescription(BaseModel):
    joint_names: list[str]


class PlantTimeouts(BaseModel):
    reply_timeout_seconds: Annotated[FiniteFloat, Field(gt=0)]


class ControlGroupConfig(BaseModel):
    # The fixture consumes the server's resolved fields alongside other controller settings.
    model_config = ConfigDict(extra="ignore")

    urdf: Path
    driven_joints: list[str]
    tool_link: str | None
    base_pose: BasePose | None
    lower_limits: list[FiniteFloat]
    upper_limits: list[FiniteFloat]
    joint_effort_limits: list[FiniteFloat]
    # The servos' reported load per radian of target lead, for arms whose servos report load
    # that way (SO-101 STS3215); such an arm reports load by it instead of actuator force.
    reported_load_percent_per_radian_of_lead: list[FiniteFloat] | None = None
    server: RobotSetupDescription
    simulation_model: SimulationModel
    sim_plant: PlantTimeouts | None = None

    # WHY: An older server can hand the fixture a torque profile with inherited
    # percentage calibration. Catch that before setting actuator limits.
    @model_validator(mode="after")
    def validate_load_calibration(self) -> Self:
        if (
            self.reported_load_percent_per_radian_of_lead is not None
            and not self.simulation_model.reports_load_percent
        ):
            raise ValueError(
                "reported_load_percent_per_radian_of_lead requires "
                "percent_of_rated_load effort units"
            )
        return self


def load_server_control_groups(socket_directory: Path) -> dict[str, ControlGroupConfig]:
    manifest = socket_directory / ".simulator-control-groups.json"
    if not manifest.is_file():
        raise FileNotFoundError(
            f"{manifest} is missing. Start the server with a simulator profile first."
        )
    names = CONTROL_GROUP_NAMES.validate_json(manifest.read_bytes())
    if not names or len(set(names)) != len(names):
        raise ValueError(f"{manifest} must list distinct simulator control groups")
    return {
        name: ControlGroupConfig.model_validate_json(
            (socket_directory / f"{name}.json").read_bytes()
        )
        for name in names
    }
