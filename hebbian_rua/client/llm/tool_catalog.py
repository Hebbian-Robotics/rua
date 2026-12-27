"""Compose the Rust-owned action schema and constrain its execution interface."""

from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, field, replace
from typing import Literal, Self

from pydantic import TypeAdapter

from hebbian_rua.bindings import _native
from hebbian_rua.client.contract.server_api import RobotControlGroupCapabilities
from hebbian_rua.client.llm.types import RobotToolSpec

JobAction = Literal["pose", "joints", "gripper"]
RobotToolName = Literal[
    "run_job",
    "preview_pose",
    "rehome",
    "stop",
    "observe_robot",
]


@dataclass(frozen=True)
class JobTarget:
    """Narrow the server's reported capabilities to the actions allowed for a group."""

    capabilities: RobotControlGroupCapabilities
    actions: frozenset[JobAction] | None = None


@dataclass(frozen=True)
class SingleControlGroupJob:
    """The adapter supplies the configured control group; the model sees no control group selector."""

    target: JobTarget | None = None


@dataclass(frozen=True)
class NamedControlGroupJob:
    control_groups: tuple[str, ...] | Mapping[str, JobTarget]

    @classmethod
    def from_capabilities(
        cls, groups: Mapping[str, RobotControlGroupCapabilities]
    ) -> Self:
        return cls({name: JobTarget(group) for name, group in groups.items()})

    def __post_init__(self) -> None:
        if (
            not self.control_groups
            or any(not control_group for control_group in self.control_groups)
            or len(set(self.control_groups)) != len(self.control_groups)
        ):
            raise ValueError("Control group names must be nonempty and unique")


@dataclass(frozen=True)
class RobotToolConfiguration:
    job_actions: frozenset[JobAction] = field(
        default_factory=lambda: frozenset({"pose", "joints", "gripper"})
    )
    job_scope: SingleControlGroupJob | NamedControlGroupJob = field(
        default_factory=SingleControlGroupJob
    )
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
    "rehome",
    "stop",
    "observe_robot",
]


@dataclass(frozen=True)
class JobTool:
    scope: SingleControlGroupJob | NamedControlGroupJob = field(
        default_factory=SingleControlGroupJob
    )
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
        job_scope=sequence.scope if sequence is not None else SingleControlGroupJob(),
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

    def serialize_target(target: JobTarget) -> dict[str, object]:
        return {
            "capabilities": target.capabilities.model_dump(mode="json"),
            "actions": sorted(target.actions) if target.actions is not None else None,
        }

    result: dict[str, object] = {
        "tools": configuration.tools,
        "actions": sorted(configuration.job_actions),
    }
    if isinstance(scope, NamedControlGroupJob):
        groups = scope.control_groups
        result["control_groups"] = (
            {name: serialize_target(target) for name, target in groups.items()}
            if isinstance(groups, Mapping)
            else groups
        )
    elif scope.target is not None:
        result["target"] = serialize_target(scope.target)
    return result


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
