from enum import StrEnum
from typing import Annotated, Literal

from pydantic import BaseModel, ConfigDict, Field

STEP_SECONDS = 0.05
JointVector = Annotated[list[float], Field(min_length=7, max_length=7)]


class Mode(StrEnum):
    OBSERVE = "observe"
    JOINTS = "joints"

    @property
    def controller(self) -> str:
        return {Mode.OBSERVE: "OSC_POSE", Mode.JOINTS: "JOINT_POSITION"}[self]


# WHY: The simulator interpreter can run without installing the RUA SDK.
class Message(BaseModel):
    model_config = ConfigDict(
        extra="forbid", strict=True, allow_inf_nan=False, frozen=True
    )


class State(Message):
    positions: JointVector
    velocities: JointVector
    efforts: JointVector


class Ready(Message):
    task: str
    controller: Literal["OSC_POSE", "JOINT_POSITION"]
    joint_names: list[str] = Field(min_length=7, max_length=7)
    state: State
    restored_state: bool


class Command(Message):
    powered: bool
    positions: JointVector
    seconds: float = Field(ge=STEP_SECONDS, le=STEP_SECONDS)
    gripper_angle: None = None


class Reading(Message):
    seconds: float = Field(ge=0)
    captured_monotonic_ns: int = Field(gt=0)
    state: State


class Sample(Message):
    step: int = Field(ge=0)
    reading: Reading


class ToolSample(Sample):
    reward: float
    success: bool


class JointSample(Sample):
    command: Command
    native_goal: JointVector | None
