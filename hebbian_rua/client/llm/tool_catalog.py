"""Compose the Rust-owned action schema and constrain its execution interface."""

from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass, field, replace
from typing import Literal

from pydantic import TypeAdapter

from hebbian_rua.bindings import _native
from hebbian_rua.client.llm.types import RobotToolSpec

JobAction = Literal["pose", "joints", "gripper"]
RobotToolName = Literal[
    "describe_robot",
    "run_job",
    "preview_pose",
    "move_arms",
    "set_arm_gripper",
    "rehome",
    "stop",
    "observe_robot",
]


@dataclass(frozen=True)
class SingleArmJob:
    """The adapter supplies the configured arm; the model sees no arm selector."""


@dataclass(frozen=True)
class NamedArmJob:
    arms: tuple[str, ...]

    def __post_init__(self) -> None:
        if (
            not self.arms
            or any(not arm for arm in self.arms)
            or len(set(self.arms)) != len(self.arms)
        ):
            raise ValueError("Named-arm jobs need nonempty, unique arm names")


@dataclass(frozen=True)
class RobotToolConfiguration:
    job_actions: frozenset[JobAction] = field(
        default_factory=lambda: frozenset({"pose", "joints", "gripper"})
    )
    job_scope: SingleArmJob | NamedArmJob = field(default_factory=SingleArmJob)
    tools: tuple[RobotToolName, ...] = (
        "run_job",
        "preview_pose",
        "stop",
        "observe_robot",
    )

    def __post_init__(self) -> None:
        if not self.job_actions <= {"pose", "joints", "gripper"}:
            raise ValueError("Unknown job action")
        if "run_job" in self.tools and not self.job_actions:
            raise ValueError("A job needs at least one available action")
        if len(set(self.tools)) != len(self.tools):
            raise ValueError("Tool names must be unique")


StandaloneToolName = Literal[
    "preview_pose",
    "move_arms",
    "set_arm_gripper",
    "rehome",
    "stop",
    "observe_robot",
    "describe_robot",
]


@dataclass(frozen=True)
class JobTool:
    scope: SingleArmJob | NamedArmJob = field(default_factory=SingleArmJob)
    actions: frozenset[JobAction] = field(
        default_factory=lambda: frozenset({"pose", "joints", "gripper"})
    )
    name: Literal["run_job"] = field(default="run_job", init=False)


@dataclass(frozen=True)
class StandaloneTool:
    name: StandaloneToolName


type RobotToolCapability = JobTool | StandaloneTool
type ToolTransformation = Callable[
    [tuple[RobotToolCapability, ...]], Iterable[RobotToolCapability]
]


def all_robot_tool_capabilities() -> tuple[RobotToolCapability, ...]:
    name_adapter = TypeAdapter(StandaloneToolName)
    return tuple(
        JobTool()
        if name == "run_job"
        else StandaloneTool(name_adapter.validate_python(name))
        for name in _native.tool_names()
    )


def default_robot_tool_mapping(
    capabilities: Sequence[RobotToolCapability],
) -> tuple[RobotToolCapability, ...]:
    names = RobotToolConfiguration().tools
    return tuple(tool for tool in capabilities if tool.name in names)


def capabilities_from_configuration(
    configuration: RobotToolConfiguration,
) -> tuple[RobotToolCapability, ...]:
    capabilities_by_name = {tool.name: tool for tool in all_robot_tool_capabilities()}
    return tuple(
        JobTool(scope=configuration.job_scope, actions=configuration.job_actions)
        if isinstance(capabilities_by_name[name], JobTool)
        else capabilities_by_name[name]
        for name in configuration.tools
    )


def configuration_from_capabilities(
    capabilities: Sequence[RobotToolCapability],
) -> RobotToolConfiguration:
    sequence = next((tool for tool in capabilities if isinstance(tool, JobTool)), None)
    return RobotToolConfiguration(
        job_actions=sequence.actions if sequence is not None else frozenset(),
        job_scope=sequence.scope if sequence is not None else SingleArmJob(),
        tools=tuple(tool.name for tool in capabilities),
    )


def filter_job_actions(
    keep: Callable[[JobAction], bool],
) -> ToolTransformation:
    def transform(
        capabilities: tuple[RobotToolCapability, ...],
    ) -> tuple[RobotToolCapability, ...]:
        return tuple(
            replace(
                tool,
                actions=frozenset(action for action in tool.actions if keep(action)),
            )
            if isinstance(tool, JobTool)
            else tool
            for tool in capabilities
        )

    return transform


def native_configuration(configuration: RobotToolConfiguration) -> dict[str, object]:
    scope = configuration.job_scope
    return {
        "tools": configuration.tools,
        "actions": sorted(configuration.job_actions),
        "arms": scope.arms if isinstance(scope, NamedArmJob) else None,
    }


def create_robot_tool_catalog(
    configuration: RobotToolConfiguration | Sequence[RobotToolCapability] | None = None,
) -> list[RobotToolSpec]:
    if configuration is None:
        configuration = RobotToolConfiguration()
    elif not isinstance(configuration, RobotToolConfiguration):
        configuration = configuration_from_capabilities(configuration)
    return [
        RobotToolSpec(tool["name"], tool["description"], tool["parameters"])
        for tool in _native.tool_catalog(native_configuration(configuration))
    ]
