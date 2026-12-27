import json
import os
import subprocess
import tomllib
from pathlib import Path

from rua_dev.generated import check_generated_files_preserving_checkout
from rua_dev.generators import catalog, commands, routes
from rua_dev.models import SdkTarget

CONFIGURATION_SCHEMA_PATH = Path("schemas/group-configuration.schema.json")
OBSERVATION_SCHEMA_PATH = Path("schemas/observation.schema.json")
SIM_SCHEMA_PATH = Path("schemas/sim-plant.schema.json")
OPENAPI_PATH = Path("schemas/openapi.json")
CATALOG_PATH = Path("schemas/robot-tools.json")
TOOL_DEFAULTS_PATH = Path("schemas/robot-tool-defaults.json")
CONTEXT_PATH = Path("schemas/robot-context.json")
RESPONSE_FIELDS_PATH = Path("schemas/robot-model-response-fields.json")
OUTCOMES_PATH = Path("schemas/robot-tool-outcomes.json")
OUTPUT_UNITS_PATH = Path("schemas/robot-tool-output-units.json")
INPUT_UNITS_PATH = Path("schemas/robot-tool-input-units.json")
OBSERVATION_MODELS_PATH = Path("hebbian_rua/adapters/contract.py")
SIM_MODELS_PATH = Path("hebbian_rua/simulator/contract.py")
PYTHON_MODELS_PATH = Path("hebbian_rua/client/contract/server_api.py")
TYPESCRIPT_MODELS_PATH = Path("typescript-client/src/generated/api-schemas.ts")
TYPESCRIPT_WIRE_TYPES_PATH = Path("typescript-client/src/generated/api-wire-types.ts")
SCHEMA_PATHS = (
    CONFIGURATION_SCHEMA_PATH,
    OBSERVATION_SCHEMA_PATH,
    SIM_SCHEMA_PATH,
    OPENAPI_PATH,
    CATALOG_PATH,
    TOOL_DEFAULTS_PATH,
    CONTEXT_PATH,
    INPUT_UNITS_PATH,
    OUTPUT_UNITS_PATH,
    OUTCOMES_PATH,
    RESPONSE_FIELDS_PATH,
)
SDK_PATHS = {
    SdkTarget.PYTHON: (commands.PYTHON_PATH, catalog.PYTHON_PATH),
    SdkTarget.RUST: (commands.RUST_PATH, routes.RUST_PATH),
    SdkTarget.TYPESCRIPT: (
        TYPESCRIPT_MODELS_PATH,
        TYPESCRIPT_WIRE_TYPES_PATH,
        catalog.TYPESCRIPT_PATH,
        commands.TYPESCRIPT_PATH,
        routes.TYPESCRIPT_PATH,
    ),
}


def available_sdk_targets() -> frozenset[SdkTarget]:
    directories = {
        SdkTarget.PYTHON: Path("hebbian_rua/client"),
        SdkTarget.RUST: Path("sdk"),
        SdkTarget.TYPESCRIPT: Path("typescript-client"),
    }
    return frozenset(
        target for target, directory in directories.items() if directory.is_dir()
    )


def generate_contracts(targets: frozenset[SdkTarget], *, check: bool = False) -> None:
    unavailable_targets = targets - available_sdk_targets()
    if not targets or unavailable_targets:
        raise ValueError(
            "Select SDK components present in this checkout; unavailable: "
            + ", ".join(sorted(unavailable_targets))
        )
    if check:
        check_generated_files_preserving_checkout(
            generated_paths(targets), lambda: write_contracts(targets)
        )
        return
    write_contracts(targets)


def generated_paths(targets: frozenset[SdkTarget]) -> list[Path]:
    paths = [
        *SCHEMA_PATHS,
        *[
            path
            for target in SdkTarget
            if target in targets
            for path in SDK_PATHS[target]
        ],
    ]
    if SdkTarget.PYTHON in targets:
        paths.extend(output for _, _, output in python_model_schemas())
    return paths


def write_contracts(targets: frozenset[SdkTarget]) -> None:
    server_manifest = tomllib.loads(Path("server/Cargo.toml").read_text())
    server_version = server_manifest["package"]["version"]
    for schema_arguments, destination in (
        (["--group-configuration"], CONFIGURATION_SCHEMA_PATH),
        (["--observation"], OBSERVATION_SCHEMA_PATH),
        (["--sim-plant"], SIM_SCHEMA_PATH),
        (["--openapi", server_version], OPENAPI_PATH),
    ):
        result = subprocess.run(
            [
                "cargo",
                "run",
                "--locked",
                "--quiet",
                "--package",
                "hebbian-rua-schema",
                "--",
                *schema_arguments,
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        Path(destination).write_text(result.stdout)
    for arguments, destination in (
        ([], CATALOG_PATH),
        (["--", "--defaults"], TOOL_DEFAULTS_PATH),
        (["--", "--context"], CONTEXT_PATH),
        (["--", "--response-fields"], RESPONSE_FIELDS_PATH),
        (["--", "--outcomes"], OUTCOMES_PATH),
        (["--", "--output-units"], OUTPUT_UNITS_PATH),
        (["--", "--input-units"], INPUT_UNITS_PATH),
    ):
        result = subprocess.run(
            [
                "cargo",
                "run",
                "--locked",
                "--quiet",
                "--package",
                "hebbian-rua-contracts",
                "--example",
                "robot_tool_catalog",
                *arguments,
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        Path(destination).write_text(result.stdout)

    openapi_document = json.loads(OPENAPI_PATH.read_text())
    catalog.generate(
        json.loads(CATALOG_PATH.read_text()),
        json.loads(TOOL_DEFAULTS_PATH.read_text()),
        json.loads(CONTEXT_PATH.read_text()),
        json.loads(INPUT_UNITS_PATH.read_text()),
        json.loads(OUTPUT_UNITS_PATH.read_text()),
        json.loads(OUTCOMES_PATH.read_text()),
        json.loads(RESPONSE_FIELDS_PATH.read_text()),
        targets,
    )
    commands.generate(openapi_document, targets)
    routes.generate(openapi_document, targets)

    if SdkTarget.PYTHON in targets:
        generate_python_models()
    if SdkTarget.RUST in targets:
        subprocess.run(
            [
                "rustfmt",
                "--edition",
                "2024",
                str(commands.RUST_PATH),
                str(routes.RUST_PATH),
            ],
            check=True,
        )
    if SdkTarget.TYPESCRIPT in targets:
        generate_typescript_models()


def python_model_schemas() -> list[tuple[Path, str, Path]]:
    schemas = [(OPENAPI_PATH, "openapi", PYTHON_MODELS_PATH)]
    if OBSERVATION_MODELS_PATH.parent.is_dir():
        schemas.append((OBSERVATION_SCHEMA_PATH, "jsonschema", OBSERVATION_MODELS_PATH))
    if SIM_MODELS_PATH.parent.is_dir():
        schemas.append((SIM_SCHEMA_PATH, "jsonschema", SIM_MODELS_PATH))
    return schemas


def allow_declared_extra_fields(schema_path: Path, models_path: Path) -> None:
    # CONSTRAINT: datamodel-codegen applies `--extra-fields forbid` to every model,
    # even one whose schema sets `additionalProperties: true`.
    components = json.loads(schema_path.read_text())["components"]["schemas"]
    open_models = [
        name
        for name, schema in components.items()
        if schema.get("additionalProperties") is True and schema.get("properties")
    ]
    models = models_path.read_text()
    for name in open_models:
        forbidden = (
            f"class {name}(BaseModel):\n    model_config = ConfigDict(\n"
            '        extra="forbid",\n'
        )
        if models.count(forbidden) != 1:
            raise RuntimeError(
                f"Expected one generated model {name} forbidding extra fields"
            )
        models = models.replace(forbidden, forbidden.replace('"forbid"', '"allow"'))
    models_path.write_text(models)


def generate_python_models() -> None:
    for schema_path, input_format, output_path in python_model_schemas():
        subprocess.run(
            [
                "datamodel-codegen",
                "--input",
                str(schema_path),
                "--input-file-type",
                input_format,
                "--output",
                str(output_path),
                "--output-model-type",
                "pydantic_v2.BaseModel",
                "--strict-types",
                "float",
                "bool",
                "--formatters",
                "ruff-format",
                "ruff-check",
                "--extra-fields",
                "forbid",
                "--enable-faux-immutability",
                "--use-annotated",
                "--field-constraints",
                "--use-standard-collections",
                "--use-union-operator",
                "--target-python-version",
                "3.12",
                "--use-title-as-name",
                "--collapse-root-models",
                "--use-one-literal-as-default",
                "--disable-timestamp",
                "--use-double-quotes",
                *(
                    ["--strict-nullable", "--set-default-enum-member"]
                    if input_format == "openapi"
                    else ["--enum-field-as-literal", "one", "--use-specialized-enum"]
                ),
            ],
            check=True,
        )
    allow_declared_extra_fields(OPENAPI_PATH, PYTHON_MODELS_PATH)
    python_outputs = [str(commands.PYTHON_PATH), str(catalog.PYTHON_PATH)]
    subprocess.run(["ruff", "check", "--fix", *python_outputs], check=True)
    subprocess.run(["ruff", "format", *python_outputs], check=True)


def generate_typescript_models() -> None:
    subprocess.run(
        ["pnpm", "exec", "kubb", "generate", "--no-lockfile"],
        env={**os.environ, "KUBB_DISABLE_TELEMETRY": "1"},
        check=True,
    )
    # CONSTRAINT: Kubb gives recursive unions a bare ZodType. Bind Event to the
    # recursive type generated from the same OpenAPI component by its TS plugin.
    validators = TYPESCRIPT_MODELS_PATH.read_text()
    untyped_event = "export const eventSchema: z.ZodType ="
    if validators.count(untyped_event) != 1:
        raise RuntimeError("Expected one untyped recursive event schema from Kubb")
    TYPESCRIPT_MODELS_PATH.write_text(
        validators.replace(
            untyped_event,
            'export const eventSchema: z.ZodType<import("./api-wire-types.js").Event> =',
        )
    )
    subprocess.run(
        [
            "pnpm",
            "exec",
            "biome",
            "check",
            "--write",
            *[str(path) for path in SDK_PATHS[SdkTarget.TYPESCRIPT]],
        ],
        check=True,
    )
