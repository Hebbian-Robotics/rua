"""Opt-in, read-only access to saved tasks and jobs from a model loop."""

from pydantic import BaseModel, ConfigDict, Field, JsonValue

from hebbian_rua.bindings._native import HttpError
from hebbian_rua.client.contract.server_api import HistoryQuery
from hebbian_rua.client.llm.types import RobotToolCall, RobotToolResult, RobotToolSpec
from hebbian_rua.client.rua_client import RuaClient


class _QueryHistoryArguments(BaseModel):
    model_config = ConfigDict(extra="forbid")

    search: HistoryQuery | None = Field(
        default=None, description="Search saved tasks and job runs using these filters."
    )
    run_id: str | None = Field(
        default=None,
        min_length=1,
        description="Read the execution trace for this job run.",
    )


def _parameters_schema() -> dict[str, JsonValue]:
    schema = _QueryHistoryArguments.model_json_schema()
    definitions = schema.pop("$defs", {})

    # CONSTRAINT: Some providers require nested tool argument schemas inline.
    def inline(value: JsonValue) -> JsonValue:
        if isinstance(value, dict):
            reference = value.get("$ref")
            if isinstance(reference, str) and reference.startswith("#/$defs/"):
                return inline(definitions[reference.removeprefix("#/$defs/")])
            return {key: inline(child) for key, child in value.items()}
        if isinstance(value, list):
            return [inline(child) for child in value]
        return value

    return {key: inline(value) for key, value in schema.items()}


class HistoryTool:
    """Experimental tool to query live history from a custom loop without a lease."""

    def __init__(self, server: RuaClient) -> None:
        self._server = server

    @property
    def spec(self) -> RobotToolSpec:
        return RobotToolSpec(
            name="query_history",
            description=(
                "Search previous tasks and robot jobs, or inspect one saved job trace. "
                "Pass exactly one of search or run_id. To find earlier runs for the same "
                "prompt, search for distinctive words from it, compare the returned task "
                "descriptions, then search by task_id to find linked jobs. Pass a job's "
                "run_id to see the submission, execution steps, and recorded outcome."
            ),
            parameters_schema=_parameters_schema(),
        )

    async def execute(self, call: RobotToolCall) -> RobotToolResult:
        """Return saved data as JSON in the server's original units."""
        try:
            if call.name != "query_history":
                raise ValueError(f"Unknown history tool: {call.name}")
            arguments = _QueryHistoryArguments.model_validate(call.arguments)
            if arguments.search is not None and arguments.run_id is None:
                result = await self._server.search_history(arguments.search)
            elif arguments.run_id is not None and arguments.search is None:
                result = await self._server.inspect_execution_trace(arguments.run_id)
            else:
                raise ValueError("Pass exactly one of search or run_id.")
        except (ValueError, HttpError, ConnectionError, TimeoutError) as error:
            detail = str(error)
            return RobotToolResult(call, detail, is_error=True, data=detail)

        return RobotToolResult(
            call,
            result.model_dump_json(),
            is_error=False,
            data=result.model_dump(mode="json"),
        )
